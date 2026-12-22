mod common;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use common::script::{SESSION, Script, maki_tool};
use common::sidecar::{Sidecar, client, fake_claude, maki_body};
use serde_json::{Value, json};

struct Harness {
    dir: tempfile::TempDir,
    sidecar: Sidecar,
}

fn write_scripts(dir: &Path, scripts: &[Script]) -> PathBuf {
    let scripts_dir = dir.join("scripts");
    std::fs::create_dir_all(&scripts_dir).unwrap();
    let taken = std::fs::read_dir(&scripts_dir).unwrap().count();
    for (i, script) in scripts.iter().enumerate() {
        script.write(&scripts_dir.join(format!("{:02}.jsonl", taken + i)));
    }
    scripts_dir
}

fn start(scripts: &[Script], extra_env: &[(&str, &str)]) -> Harness {
    start_with(scripts, extra_env, &[])
}

fn start_with(scripts: &[Script], extra_env: &[(&str, &str)], args: &[&str]) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let sidecar = launch(dir.path(), scripts, extra_env, args);
    Harness { dir, sidecar }
}

fn launch(dir: &Path, scripts: &[Script], extra_env: &[(&str, &str)], args: &[&str]) -> Sidecar {
    let scripts_dir = write_scripts(dir, scripts);
    let mut envs: Vec<(&str, OsString)> = vec![("FAKE_CLAUDE_SCRIPT", scripts_dir.into())];
    envs.extend(extra_env.iter().map(|(k, v)| (*k, OsString::from(v))));
    Sidecar::start_in(&dir.join("home"), &fake_claude(), dir, &envs, args)
}

impl Harness {
    fn restart(&mut self, scripts: &[Script], args: &[&str]) {
        self.sidecar.stop();
        self.sidecar = launch(self.dir.path(), scripts, &[], args);
    }

    fn saved_sessions(&self) -> Vec<String> {
        let dir = self.dir.path().join("home/config/projects/fake");
        let mut ids: Vec<String> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        ids.sort();
        ids
    }
}

fn user(text: &str) -> Value {
    json!({"role": "user", "content": [{"type": "text", "text": text, "cache_control": {"type": "ephemeral"}}]})
}

#[tokio::test]
async fn text_turns_stay_warm() {
    let script = Script::default()
        .step(json!({"args": ["--model", "claude-sonnet-5-5"]}))
        .step(json!({"args": ["--effort", "low"]}))
        .step(json!({"args": ["--tools", "", "--system-prompt-file"]}))
        .step(json!({"env": {
            "CLAUDE_CODE_ENTRYPOINT": "other",
            "ANTHROPIC_API_KEY": null,
            "ANTHROPIC_BASE_URL": null,
            "ANTHROPIC_FOUNDRY_RESOURCE": null,
            "CLAUDE_CODE_USE_BEDROCK": null,
            "DISABLE_COMPACT": "1",
            "KEEP_ME": "yes",
            "CLAUDE_CODE_MAX_OUTPUT_TOKENS": "32768",
        }}))
        .recv_user(json!([{"type": "text", "text": "hi"}]))
        .handshake()
        .message_start("msg_1")
        .thinking_block("msg_1", 0, "hmm", "c2ln")
        .text_block("msg_1", 1, "hello")
        .message_end("end_turn")
        .result()
        .recv_user(json!([{"type": "text", "text": "again"}]))
        .message_start("msg_2")
        .text_block("msg_2", 0, "hello again")
        .message_end("end_turn")
        .result();
    let h = start(
        &[script],
        &[
            ("ANTHROPIC_API_KEY", "sk-should-not-leak"),
            ("ANTHROPIC_BASE_URL", "http://example.invalid"),
            ("ANTHROPIC_FOUNDRY_RESOURCE", "x"),
            ("CLAUDE_CODE_USE_BEDROCK", "1"),
            ("CLAUDE_CODE_ENTRYPOINT", "other"),
            ("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "1000"),
            ("KEEP_ME", "yes"),
        ],
    );

    let first = h
        .sidecar
        .post(SESSION, &maki_body(json!([user("hi")])))
        .await;
    assert_eq!(first.status, 200, "{:?}", first.error);
    assert_eq!(
        first.types(),
        [
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_delta",
            "content_block_stop",
            "content_block_start",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop",
        ]
    );
    assert_eq!(
        first.events[0]["message"]["usage"]["cache_read_input_tokens"],
        5
    );
    assert_eq!(first.stop_reason(), "end_turn");
    assert_eq!(
        first.blocks(),
        [
            json!({"type": "thinking", "thinking": "hmm", "signature": "c2ln"}),
            json!({"type": "text", "text": "hello"}),
        ]
    );

    let second = h
        .sidecar
        .post(
            SESSION,
            &maki_body(json!([user("hi"), first.assistant(), user("again")])),
        )
        .await;
    assert_eq!(second.status, 200, "{:?}", second.error);
    assert_eq!(
        second.blocks(),
        [json!({"type": "text", "text": "hello again"})]
    );
}

#[tokio::test]
async fn parallel_tool_calls_are_parked_until_maki_sends_results() {
    let (a, b) = ("toolu_a", "toolu_b");
    let (in_a, in_b) = (json!({"path": "a.txt"}), json!({"path": "b.txt"}));
    let long = "x".repeat(450_000);
    let script = Script::default()
        .recv_user(json!([{"type": "text", "text": "read both"}]))
        .handshake()
        .message_start("msg_1")
        .tool_block("msg_1", 0, a, in_a.clone())
        .can_use_tool("perm_a", a, in_a.clone())
        .tool_block("msg_1", 1, b, in_b.clone())
        .message_end("tool_use")
        .can_use_tool("perm_b", b, in_b.clone())
        .tools_call("call_a", 2, a, in_a.clone())
        .tools_call("stray", 9, "toolu_unknown", json!({}))
        .recv_control(
            "stray",
            json!({"mcp_response": {"id": 9, "result": {"isError": true}}}),
        )
        .recv_control(
            "call_a",
            json!({"mcp_response": {"id": 2, "result": {"content": [{"type": "text", "text": "A"}]}}}),
        )
        .tools_call("call_b", 3, b, in_b.clone())
        .recv_control(
            "call_b",
            json!({"mcp_response": {"id": 3, "result": {"isError": true, "content": [{
                "type": "text",
                "text": format!("{}\n\n[Result cut: showing the first 400000 of 450000 characters.]", "x".repeat(400_000)),
            }]}}}),
        )
        .message_start("msg_2")
        .text_block("msg_2", 0, "done")
        .message_end("end_turn")
        .result();
    let h = start(&[script], &[]);

    let first = h
        .sidecar
        .post(SESSION, &maki_body(json!([user("read both")])))
        .await;
    assert_eq!(first.status, 200, "{:?}", first.error);
    assert_eq!(first.stop_reason(), "tool_use");
    let caller = json!({"type": "direct"});
    assert_eq!(
        first.blocks(),
        [
            json!({"type": "tool_use", "id": a, "name": "read", "input": in_a, "caller": caller}),
            json!({"type": "tool_use", "id": b, "name": "read", "input": in_b, "caller": caller}),
        ]
    );

    let results = json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": a, "content": "A"},
        {"type": "tool_result", "tool_use_id": b, "is_error": true, "content": [{"type": "text", "text": long}], "cache_control": {"type": "ephemeral"}},
    ]});
    let second = h
        .sidecar
        .post(
            SESSION,
            &maki_body(json!([user("read both"), first.assistant(), results])),
        )
        .await;
    assert_eq!(second.status, 200, "{:?}", second.error);
    assert_eq!(second.blocks(), [json!({"type": "text", "text": "done"})]);
}

const BATCH_CHUNKS: [&str; 3] = [
    r#"{"tool_calls":[{"tool":"mcp__ma"#,
    r#"ki__read","parameters":{"path":"a"}},{"tool":"read","parameters":{"path":"b"}},"#,
    r#"{"tool":"mcp__maki__grep","parameters":{"pattern":"mcp__maki__read"}}]}"#,
];
const PROBE_CHUNKS: [&str; 1] = [r#"{"tool":"mcp__maki__read","note":"mcp__maki__read"}"#];

fn prefixed_round(script: Script) -> Script {
    let batch: Value = serde_json::from_str(&BATCH_CHUNKS.concat()).unwrap();
    let probe: Value = serde_json::from_str(&PROBE_CHUNKS.concat()).unwrap();
    let result = |id: u64, text: &str| json!({"mcp_response": {"id": id, "result": {"content": [{"type": "text", "text": text}]}}});
    script
        .recv_user(text("batch it"))
        .handshake()
        .message_start("msg_1")
        .chunked_tool_block("msg_1", 0, "toolu_b", "mcp__maki__batch", &BATCH_CHUNKS)
        .can_use_tool("perm_b", "toolu_b", batch.clone())
        .chunked_tool_block("msg_1", 1, "toolu_p", "mcp__maki__probe", &PROBE_CHUNKS)
        .message_end("tool_use")
        .can_use_tool("perm_p", "toolu_p", probe.clone())
        .tools_call("call_b", 2, "toolu_b", batch)
        .recv_control("call_b", result(2, "A B"))
        .tools_call("call_p", 3, "toolu_p", probe)
        .recv_control("call_p", result(3, "P"))
        .answer("msg_2", "done")
}

async fn run_prefixed_round(h: &Harness) -> Vec<Value> {
    let first = h
        .sidecar
        .post(SESSION, &maki_body(json!([user("batch it")])))
        .await;
    assert_eq!(first.status, 200, "{:?}", first.error);
    let deltas: Vec<&str> = first
        .events
        .iter()
        .filter_map(|e| e["delta"]["partial_json"].as_str())
        .collect();
    assert_eq!(deltas[0], r#"{"tool_calls":[{"tool":""#);
    let caller = json!({"type": "direct"});
    assert_eq!(
        first.blocks(),
        [
            json!({"type": "tool_use", "id": "toolu_b", "name": "batch", "caller": caller, "input": {"tool_calls": [
                {"tool": "read", "parameters": {"path": "a"}},
                {"tool": "read", "parameters": {"path": "b"}},
                {"tool": "grep", "parameters": {"pattern": "mcp__maki__read"}},
            ]}}),
            json!({"type": "tool_use", "id": "toolu_p", "name": "probe", "caller": caller, "input": {
                "tool": "read", "note": "mcp__maki__read",
            }}),
        ]
    );

    let results = json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_b", "content": "A B"},
        {"type": "tool_result", "tool_use_id": "toolu_p", "content": "P"},
    ]});
    let mut history = vec![user("batch it"), first.assistant(), results];
    let done = h.sidecar.post(SESSION, &maki_body(json!(history))).await;
    assert_eq!(done.status, 200, "{:?}", done.error);
    assert_eq!(done.blocks(), text("done").as_array().unwrap().clone());
    history.push(done.assistant());
    history
}

#[tokio::test]
async fn prefixed_names_in_tool_input_reach_maki_short_and_stay_warm() {
    let script = prefixed_round(Script::default())
        .recv_user(text("again"))
        .answer("msg_3", "bye");
    let h = start(&[script], &[]);

    let mut history = run_prefixed_round(&h).await;
    history.push(user("again"));
    let bye = h.sidecar.post(SESSION, &maki_body(json!(history))).await;
    assert_eq!(bye.status, 200, "{:?}", bye.error);
    assert_eq!(bye.blocks(), text("bye").as_array().unwrap().clone());

    assert_eq!(h.sidecar.logged("starting claude session"), 1);
    assert_eq!(h.sidecar.logged("importing history"), 0);
    assert_eq!(h.sidecar.logged("forking claude session"), 0);
}

#[tokio::test]
async fn a_rewind_after_prefixed_names_forks_the_saved_session() {
    let first = prefixed_round(Script::default())
        .recv_user(text("again"))
        .answer("msg_3", "two");
    let rewound = Script::default()
        .forked_at("msg_2-0")
        .recv_user(text("other"))
        .handshake()
        .answer("msg_4", "three");
    let h = start(&[first, rewound], &[]);

    let history = run_prefixed_round(&h).await;
    let again = [history.clone(), vec![user("again")]].concat();
    let two = h.sidecar.post(SESSION, &maki_body(json!(again))).await;
    assert_eq!(two.blocks(), text("two").as_array().unwrap().clone());

    let other = [history, vec![user("other")]].concat();
    let three = h.sidecar.post(SESSION, &maki_body(json!(other))).await;
    assert_eq!(three.status, 200, "{:?}", three.error);
    assert_eq!(three.blocks(), text("three").as_array().unwrap().clone());
    assert_eq!(h.sidecar.logged("forking claude session"), 1);
    assert_eq!(h.sidecar.logged("importing history"), 0);
}

#[tokio::test]
async fn a_restart_after_prefixed_names_forks_the_saved_session() {
    let mut h = start(&[prefixed_round(Script::default())], &[]);
    let history = run_prefixed_round(&h).await;

    let after_restart = Script::default()
        .forked_at("msg_1-1")
        .recv_held(json!([
            {"type": "tool_result", "tool_use_id": "toolu_b", "content": text("A B")},
            {"type": "tool_result", "tool_use_id": "toolu_p", "content": text("P")},
        ]))
        .handshake()
        .held_ack()
        .recv_assistant(text("done"))
        .recv_user(text("more"))
        .answer("msg_3", "four");
    h.restart(&[after_restart], &[]);
    let more = [history, vec![user("more")]].concat();
    let four = h.sidecar.post(SESSION, &maki_body(json!(more))).await;
    assert_eq!(four.status, 200, "{:?}", four.error);
    assert_eq!(four.blocks(), text("four").as_array().unwrap().clone());
    assert_eq!(h.sidecar.logged("forking claude session"), 1);
    assert_eq!(h.sidecar.logged("importing history"), 0);
}

fn text(text: &str) -> Value {
    json!([{"type": "text", "text": text}])
}

fn answer(text: &str) -> Value {
    json!({"role": "assistant", "content": [{"type": "text", "text": text}]})
}

#[tokio::test]
async fn history_from_elsewhere_is_imported() {
    let script = Script::default()
        .step(json!({"no_arg": "--resume"}))
        .recv_held(text("a"))
        .handshake()
        .held_ack()
        .recv_assistant(json!([
            {"type": "text", "text": "hmm"},
            {"type": "tool_use", "id": "*", "name": "mcp__maki__read", "input": {"path": "a"}},
        ]))
        .recv_held(json!([{"type": "tool_result", "tool_use_id": "*", "content": text("A")}]))
        .held_ack()
        .recv_assistant(text("b"))
        .recv_user(text("c"))
        .answer("msg_1", "done");
    let h = start(&[script], &[]);
    let reply = h
        .sidecar
        .post(
            SESSION,
            &maki_body(json!([
                user("a"),
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "hmm", "signature": "c2ln"},
                    {"type": "tool_use", "id": "call:1", "name": "read", "input": {"path": "a"}},
                ]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call:1", "content": "A"}]},
                {"role": "assistant", "content": "b"},
                user("c"),
            ])),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.error);
    assert_eq!(reply.blocks(), text("done").as_array().unwrap().clone());
}

#[tokio::test]
async fn known_answers_keep_their_signed_thinking_after_a_compaction() {
    let thinking = json!({"type": "thinking", "thinking": "hmm", "signature": "c2ln"});
    let first = Script::default()
        .recv_user(text("hi"))
        .handshake()
        .message_start("msg_1")
        .thinking_block("msg_1", 0, "hmm", "c2ln")
        .text_block("msg_1", 1, "hello")
        .message_end("end_turn")
        .result()
        .recv_user(text("again"))
        .answer("msg_2", "two");
    let compacted = Script::default()
        .step(json!({"no_arg": "--resume"}))
        .recv_held(text("summary"))
        .handshake()
        .held_ack()
        .recv_assistant(json!([thinking, {"type": "text", "text": "hello"}]))
        .recv_user(text("next"))
        .answer("msg_3", "three");
    let h = start(&[first, compacted], &[]);
    let known = h
        .sidecar
        .post(SESSION, &maki_body(json!([user("hi")])))
        .await
        .assistant();
    let two = h
        .sidecar
        .post(
            SESSION,
            &maki_body(json!([user("hi"), known.clone(), user("again")])),
        )
        .await;
    assert_eq!(two.status, 200, "{:?}", two.error);
    let three = h
        .sidecar
        .post(
            SESSION,
            &maki_body(json!([user("summary"), known, user("next")])),
        )
        .await;
    assert_eq!(three.status, 200, "{:?}", three.error);
}

#[tokio::test]
async fn an_answer_to_a_held_message_fails_the_import() {
    let script = Script::default()
        .recv_held(text("a"))
        .handshake()
        .message_start("msg_1");
    let h = start(&[script], &[]);
    let reply = h
        .sidecar
        .post(
            SESSION,
            &maki_body(json!([user("a"), answer("b"), user("c")])),
        )
        .await;
    let error = reply.error.unwrap();
    assert_eq!(error["error"]["type"], "permission_error");
    let message = error["error"]["message"].to_string();
    assert!(message.contains("the import failed"), "{message}");
}

#[tokio::test]
async fn rewinds_and_restarts_fork_the_saved_session() {
    let first = Script::default()
        .step(json!({"no_arg": "--resume"}))
        .recv_user(text("hi"))
        .handshake()
        .answer("msg_1", "one")
        .recv_user(text("again"))
        .answer("msg_2", "two");
    let rewound = Script::default()
        .forked_at("msg_1-0")
        .recv_user(text("other"))
        .handshake()
        .answer("msg_3", "three");
    let mut h = start(&[first, rewound], &[]);
    for (messages, want) in [
        (json!([user("hi")]), "one"),
        (json!([user("hi"), answer("one"), user("again")]), "two"),
        (json!([user("hi"), answer("one"), user("other")]), "three"),
    ] {
        let reply = h.sidecar.post(SESSION, &maki_body(messages)).await;
        assert_eq!(reply.status, 200, "{:?}", reply.error);
        assert_eq!(reply.blocks(), [answer(want)["content"][0].clone()]);
    }
    assert_eq!(h.saved_sessions().len(), 2);

    let after_restart = Script::default()
        .forked_at("msg_1-0")
        .recv_held(text("other"))
        .handshake()
        .held_ack()
        .recv_assistant(text("three"))
        .recv_user(text("more"))
        .answer("msg_4", "four");
    h.restart(&[after_restart], &[]);
    let reply = h
        .sidecar
        .post(
            SESSION,
            &maki_body(json!([
                user("hi"),
                answer("one"),
                user("other"),
                answer("three"),
                user("more")
            ])),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.error);
    assert_eq!(reply.blocks(), [answer("four")["content"][0].clone()]);
    assert_eq!(h.saved_sessions().len(), 3);

    h.restart(&[], &["--session-max-age-secs", "0"]);
    for _ in 0..50 {
        if h.saved_sessions().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(h.saved_sessions(), Vec::<String>::new());
    let records = std::fs::read_dir(h.dir.path().join("home/state/sessions")).unwrap();
    assert_eq!(records.count(), 0);
}

#[tokio::test]
async fn a_filled_in_tool_result_diverges_and_the_retry_forks() {
    let input = json!({"path": "a.txt"});
    let first = Script::default()
        .recv_user(text("read"))
        .handshake()
        .message_start("msg_1")
        .tool_block("msg_1", 0, "toolu_a", input.clone())
        .message_end("tool_use")
        .can_use_tool("perm", "toolu_a", input.clone())
        .tools_call("call", 2, "toolu_a", input.clone())
        .recv_control("call", json!({"mcp_response": {"id": 2}}))
        .send(json!({"type": "user", "parent_tool_use_id": null, "session_id": SESSION, "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_a", "is_error": true, "content": [{"type": "text", "text": "[Tool result missing due to internal error]"}]},
        ]}}));
    let retry = Script::default()
        .forked_at("msg_1-0")
        .recv_user(json!([{"type": "tool_result", "tool_use_id": "toolu_a", "content": text("A")}]))
        .handshake()
        .answer("msg_2", "done");
    let h = start(&[first, retry], &[]);

    let call = h
        .sidecar
        .post(SESSION, &maki_body(json!([user("read")])))
        .await;
    assert_eq!(call.stop_reason(), "tool_use");
    let messages = json!([
        user("read"),
        call.assistant(),
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_a", "content": "A"}]},
    ]);
    let diverged = h.sidecar.post(SESSION, &maki_body(messages.clone())).await;
    let error = diverged.error.unwrap();
    assert_eq!(error["error"]["type"], "api_error");
    let message = error["error"]["message"].to_string();
    assert!(message.contains("changed the conversation"), "{message}");

    let retried = h.sidecar.post(SESSION, &maki_body(messages)).await;
    assert_eq!(retried.status, 200, "{:?}", retried.error);
    assert_eq!(retried.blocks(), [answer("done")["content"][0].clone()]);
}

#[tokio::test]
async fn requests_need_the_token() {
    let h = start(&[], &[]);
    let reply = h
        .sidecar
        .post_with_token(SESSION, &maki_body(json!([user("hi")])), "wrong")
        .await;
    assert_eq!(reply.status, 401);
    assert_eq!(
        reply.error.unwrap()["error"]["type"],
        "authentication_error"
    );
}

#[tokio::test]
async fn a_crash_is_an_error_maki_doesnt_retry() {
    let script = Script::default()
        .recv_user(json!([{"type": "text", "text": "hi"}]))
        .step(json!({"stderr": "boom: not signed in"}))
        .step(json!({"exit": 3}));
    let h = start(&[script], &[]);
    let reply = h
        .sidecar
        .post(SESSION, &maki_body(json!([user("hi")])))
        .await;
    let error = reply.error.unwrap();
    assert_eq!(error["error"]["type"], "permission_error");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("boom: not signed in"),
        "{error}"
    );
}

#[tokio::test]
async fn subagents_in_one_session_keep_their_processes() {
    let agent = |name: &str| {
        Script::default()
            .recv_user(text(&format!("{name} 1")))
            .handshake()
            .answer("msg_1", &format!("{name} one"))
            .recv_user(text(&format!("{name} 2")))
            .answer("msg_2", &format!("{name} two"))
    };
    let h = start(&[agent("alpha"), agent("beta")], &[]);
    let mut histories = [vec![user("alpha 1")], vec![user("beta 1")]];
    for round in ["one", "two"] {
        for (name, history) in ["alpha", "beta"].iter().zip(&mut histories) {
            let reply = h.sidecar.post(SESSION, &maki_body(json!(history))).await;
            assert_eq!(reply.status, 200, "{:?}", reply.error);
            let want = format!("{name} {round}");
            assert_eq!(reply.blocks(), [answer(&want)["content"][0].clone()]);
            history.extend([answer(&want), user(&format!("{name} 2"))]);
        }
    }
    assert_eq!(h.sidecar.logged("importing history"), 0);
    assert_eq!(h.sidecar.logged("forking claude session"), 0);
}

fn get_usage(session: u64, week: u64) -> Value {
    json!({
        "subscription_type": "max",
        "rate_limits": {"limits": [
            {"kind": "session", "percent": session, "resets_at": "2026-11-26T20:00:00+00:00", "scope": null},
            {"kind": "weekly_all", "percent": week, "resets_at": "2026-12-01T14:00:00+00:00", "scope": null},
        ]},
    })
}

fn rate_limit_event(five_hour: f64) -> Value {
    json!({"type": "rate_limit_event", "session_id": SESSION, "rate_limit_info": {
        "status": "allowed", "rateLimitType": "five_hour", "isUsingOverage": false,
        "unifiedWindows": {"five_hour": {"utilization": five_hour, "resetsAt": 1795705800u64, "status": "allowed"}},
    }})
}

#[tokio::test]
async fn one_probe_answers_models_and_usage_until_the_cache_ages() {
    let probe = Script::default()
        .step(json!({"args": ["--no-session-persistence"]}))
        .step(json!({"no_arg": "--session-id"}))
        .step(json!({"env": {"CLAUDE_CODE_ENTRYPOINT": "maki"}}))
        .recv_request("usage", "get_usage")
        .recv_request("models", "initialize")
        .respond("usage", get_usage(40, 7))
        .respond("models", json!({"models": [
            {"value": "default", "resolvedModel": "claude-opus-5-5", "displayName": "Default (recommended)"},
            {"value": "opus", "resolvedModel": "claude-opus-5-5", "displayName": "Opus 5.5"},
            {"value": "haiku", "resolvedModel": "claude-haiku-5-5", "displayName": "Haiku 5.5"},
        ]}));
    let h = start(&[probe], &[]);

    let models = h.sidecar.client("models");
    assert!(models.ok, "{}", models.stderr);
    assert_eq!(models.out["status"], 200);
    let ids: Vec<&Value> = models.out["body"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| &m["id"])
        .collect();
    assert_eq!(ids, [&json!("claude-opus-5-5"), &json!("claude-haiku-5-5")]);

    for _ in 0..2 {
        let usage = h.sidecar.client("usage");
        assert_eq!(
            usage.out,
            json!({"status": 200, "body": {"plan": "Max", "limits": [
                {"label": "5-hour", "percentage": 40, "reset_at": "2026-11-26T20:00:00+00:00"},
                {"label": "Weekly", "percentage": 7, "reset_at": "2026-12-01T14:00:00+00:00"},
            ]}}),
            "{}",
            usage.stderr
        );
    }
    assert_eq!(h.sidecar.client("models").out, models.out);
}

#[tokio::test]
async fn live_processes_answer_get_usage_and_newer_rate_limit_events_win() {
    let script = Script::default()
        .recv_user(json!([{"type": "text", "text": "hi"}]))
        .handshake()
        .message_start("msg_1")
        .send(rate_limit_event(0.5))
        .text_block("msg_1", 0, "hello")
        .message_end("end_turn")
        .result()
        .recv_request("maki-1", "get_usage")
        .respond("maki-1", get_usage(60, 9))
        .recv_user(json!([{"type": "text", "text": "again"}]))
        .message_start("msg_2")
        .send(rate_limit_event(0.875))
        .text_block("msg_2", 0, "hello again")
        .message_end("end_turn")
        .result();
    let h = start(&[script], &[]);

    let first = h
        .sidecar
        .post(SESSION, &maki_body(json!([user("hi")])))
        .await;
    assert_eq!(first.status, 200, "{:?}", first.error);
    let usage = h.sidecar.client("usage");
    assert_eq!(
        usage.out["body"]["limits"][0]["percentage"], 60,
        "{}",
        usage.stderr
    );

    let second = h
        .sidecar
        .post(
            SESSION,
            &maki_body(json!([user("hi"), first.assistant(), user("again")])),
        )
        .await;
    assert_eq!(second.status, 200, "{:?}", second.error);
    let usage = h.sidecar.client("usage");
    assert_eq!(
        usage.out["body"]["limits"],
        json!([
            {"label": "5-hour", "percentage": 88, "reset_at": 1795705800000u64},
            {"label": "Weekly", "percentage": 9, "reset_at": "2026-12-01T14:00:00+00:00"},
        ])
    );
}

#[tokio::test]
async fn a_probe_without_limits_is_retried_until_one_has_them() {
    let refused = Script::default()
        .recv_request("usage", "get_usage")
        .recv_request("models", "initialize")
        .respond(
            "usage",
            json!({"subscription_type": "max", "rate_limits_available": true, "rate_limits": null}),
        )
        .respond("models", json!({"models": []}));
    let answered = Script::default()
        .recv_request("usage", "get_usage")
        .recv_request("models", "initialize")
        .respond("usage", get_usage(40, 7))
        .respond("models", json!({"models": []}));
    let h = start_with(&[refused, answered], &[], &["--usage-fresh-secs", "0"]);

    let usage = h.sidecar.client("usage");
    assert_eq!(
        usage.out["body"]["limits"][0]["label"], "Limits",
        "{}",
        usage.stderr
    );
    for _ in 0..2 {
        let usage = h.sidecar.client("usage");
        assert_eq!(
            usage.out["body"]["limits"][0]["percentage"], 40,
            "{}",
            usage.stderr
        );
    }
    assert_eq!(h.sidecar.logged("the usage probe failed"), 0);
}

#[tokio::test]
async fn a_failed_probe_is_an_api_error() {
    let probe = Script::default()
        .recv_request("usage", "get_usage")
        .step(json!({"exit": 1}));
    let h = start(&[probe], &[]);
    let usage = h.sidecar.client("usage");
    assert!(usage.ok, "{}", usage.stderr);
    assert_eq!(usage.out["status"], 500);
    assert_eq!(usage.out["body"]["error"]["type"], "api_error");
}

#[tokio::test]
async fn the_client_needs_the_token_and_a_running_sidecar() {
    let mut h = start(&[], &[]);
    let wrong = client(h.sidecar.port(), "wrong", "usage");
    assert_eq!(wrong.out["status"], 401);
    let port = h.sidecar.port().to_owned();
    h.sidecar.stop();
    let gone = client(&port, "x", "usage");
    assert!(!gone.ok);
    assert!(gone.stderr.contains("unreachable"), "{}", gone.stderr);
}

#[tokio::test]
async fn a_restart_keeps_the_port_and_token_it_is_given() {
    let mut first = start(&[], &[]);
    let (port, token) = (first.sidecar.port().to_owned(), first.sidecar.token.clone());
    first.sidecar.stop();
    let again = start(
        &[],
        &[
            ("MAKI_CLAUDE_AGENT_PORT", &port),
            ("MAKI_CLAUDE_AGENT_TOKEN", &token),
        ],
    );
    assert_eq!(again.sidecar.port(), port);
    assert_eq!(again.sidecar.token, token);
}

#[tokio::test]
async fn a_cancelled_turn_interrupts_claude_and_the_next_request_forks() {
    let first = Script::default()
        .recv_user(text("hi"))
        .handshake()
        .answer("msg_1", "one")
        .recv_user(text("slow"))
        .message_start("msg_2")
        .stream(json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}))
        .stream(json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "tick"}}))
        .recv(json!({"type": "control_request", "request": {"subtype": "interrupt"}}))
        .step(json!({"touch": "interrupted"}))
        .send(json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "session_id": SESSION}));
    let cut = json!({"role": "assistant", "content": [{"type": "text", "text": "tick\n\n[cut]"}]});
    let retry = Script::default()
        .forked_at("msg_1-0")
        .recv_held(text("slow"))
        .handshake()
        .held_ack()
        .recv_assistant(json!([{"type": "text", "text": "tick\n\n[cut]"}]))
        .recv_user(text("next"))
        .answer("msg_3", "three");
    let h = start(&[first, retry], &[]);
    let one = h
        .sidecar
        .post(SESSION, &maki_body(json!([user("hi")])))
        .await;
    assert_eq!(one.status, 200, "{:?}", one.error);
    let slow = json!([user("hi"), answer("one"), user("slow")]);
    h.sidecar
        .post_and_cancel(SESSION, &maki_body(slow), "content_block_delta", 1)
        .await;
    let marker = h.dir.path().join("home/config/interrupted");
    for _ in 0..50 {
        if marker.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(marker.exists(), "claude got no interrupt");

    let messages = json!([user("hi"), answer("one"), user("slow"), cut, user("next")]);
    let reply = h.sidecar.post(SESSION, &maki_body(messages)).await;
    assert_eq!(reply.status, 200, "{:?}", reply.error);
    assert_eq!(reply.blocks(), [answer("three")["content"][0].clone()]);
}

#[tokio::test]
async fn a_quiet_claude_gets_pings_and_then_a_timeout() {
    let mut script = Script::default()
        .recv_user(text("hi"))
        .handshake()
        .step(json!({"sleep_ms": 2500}))
        .answer("msg_1", "one")
        .recv_user(text("again"))
        .message_start("msg_2");
    for _ in 0..8 {
        script = script
            .step(json!({"sleep_ms": 1000}))
            .send(json!({"type": "keep_alive"}));
    }
    let script = script.answer("msg_2", "two");
    let h = start_with(&[script], &[], &["--silence-timeout-secs", "4"]);
    let one = h
        .sidecar
        .post(SESSION, &maki_body(json!([user("hi")])))
        .await;
    assert_eq!(one.blocks(), [answer("one")["content"][0].clone()]);
    assert!(one.pings >= 1, "no ping while claude was quiet");

    let two = h
        .sidecar
        .post(
            SESSION,
            &maki_body(json!([user("hi"), answer("one"), user("again")])),
        )
        .await;
    let error = two.error.expect("a timeout");
    assert_eq!(error["error"]["type"], "permission_error");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("sent nothing for 4 s"),
        "{error}"
    );
}

#[tokio::test]
async fn api_errors_from_claude_keep_their_status() {
    let script = Script::default()
        .recv_user(text("hi"))
        .handshake()
        .send(json!({"type": "assistant", "parent_tool_use_id": null, "session_id": SESSION, "uuid": "e-0", "error": "rate_limit", "message": {
            "id": "e", "role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": "API Error: Request rejected (429) · rate limited"}],
        }}))
        .send(json!({"type": "result", "subtype": "success", "is_error": true, "api_error_status": 429, "session_id": SESSION,
            "result": "API Error: Request rejected (429) · rate limited"}));
    let h = start(&[script], &[]);
    let reply = h
        .sidecar
        .post(SESSION, &maki_body(json!([user("hi")])))
        .await;
    let error = reply.error.expect("an error");
    assert_eq!(error["error"]["type"], "rate_limit_error");
    assert_eq!(
        error["error"]["message"],
        "API Error: Request rejected (429) · rate limited"
    );
}

#[tokio::test]
async fn a_dropped_connection_is_an_error_maki_retries() {
    let dropped = "API Error: Connection dropped (ECONNRESET). A VPN, firewall, or security software can cause this. Check those or switch networks, then try again.";
    let script = Script::default()
        .recv_user(text("hi"))
        .handshake()
        .send(json!({"type": "assistant", "parent_tool_use_id": null, "session_id": SESSION, "uuid": "e-0", "error": "server_error", "message": {
            "id": "e", "role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": dropped}],
        }}))
        .send(json!({"type": "result", "subtype": "success", "is_error": true, "api_error_status": null, "session_id": SESSION,
            "result": dropped}));
    let h = start(&[script], &[]);
    let reply = h
        .sidecar
        .post(SESSION, &maki_body(json!([user("hi")])))
        .await;
    let error = reply.error.expect("an error");
    assert_eq!(error["error"]["type"], "api_error");
    assert_eq!(error["error"]["message"], dropped);
}

fn overage_event() -> Value {
    json!({"type": "rate_limit_event", "session_id": SESSION, "rate_limit_info": {
        "status": "allowed", "rateLimitType": "five_hour", "isUsingOverage": true, "resetsAt": 4102444800u64,
    }})
}

#[tokio::test]
async fn usage_credits_dont_stop_a_turn() {
    let script = Script::default()
        .recv_user(text("hi"))
        .handshake()
        .message_start("msg_1")
        .send(overage_event())
        .text_block("msg_1", 0, "one")
        .message_end("end_turn")
        .result();
    let h = start(&[script], &[]);
    let reply = h
        .sidecar
        .post(SESSION, &maki_body(json!([user("hi")])))
        .await;
    assert_eq!(
        reply.blocks(),
        [answer("one")["content"][0].clone()],
        "{:?}",
        reply.error
    );
}

fn with_settings(mut body: Value, effort: &str, max_tokens: u64, tools: &[&str]) -> Value {
    body["output_config"] = json!({"effort": effort});
    body["max_tokens"] = max_tokens.into();
    body["tools"] = tools.iter().map(|t| maki_tool(t)).collect();
    body
}

#[tokio::test]
async fn effort_tokens_and_tools_change_on_the_live_process() {
    let script = Script::default()
        .recv_user(text("hi"))
        .handshake()
        .answer("msg_1", "one")
        .recv(json!({"type": "control_request", "request_id": "maki-1", "request": {"subtype": "apply_flag_settings", "settings": {
            "effortLevel": "max", "env": {"CLAUDE_CODE_MAX_OUTPUT_TOKENS": "128000"},
        }}}))
        .respond("maki-1", json!({}))
        .recv(json!({"type": "control_request", "request_id": "maki-2", "request": {"subtype": "mcp_message", "server_name": "maki", "message": {
            "jsonrpc": "2.0", "method": "notifications/tools/list_changed",
        }}}))
        .respond("maki-2", json!({}))
        .tools_list("relist", 2, &["read", "bash"])
        .recv_user(text("again"))
        .answer("msg_2", "two");
    let h = start(&[script], &[]);
    let one = h
        .sidecar
        .post(SESSION, &maki_body(json!([user("hi")])))
        .await;
    assert_eq!(one.status, 200, "{:?}", one.error);
    let body = with_settings(
        maki_body(json!([user("hi"), answer("one"), user("again")])),
        "max",
        128000,
        &["read", "bash"],
    );
    let two = h.sidecar.post(SESSION, &body).await;
    assert_eq!(
        two.blocks(),
        [answer("two")["content"][0].clone()],
        "{:?}",
        two.error
    );
}

#[tokio::test]
async fn a_claude_that_ignores_new_tools_is_replaced_by_a_fork() {
    let first = Script::default()
        .recv_user(text("hi"))
        .handshake()
        .answer("msg_1", "one")
        .recv(json!({"type": "control_request", "request_id": "maki-1", "request": {"subtype": "mcp_message"}}))
        .respond("maki-1", json!({}));
    let fork = Script::default()
        .forked_at("msg_1-0")
        .recv_user(text("again"))
        .handshake_with(&["read", "bash"])
        .answer("msg_2", "two");
    let h = start(&[first, fork], &[]);
    let one = h
        .sidecar
        .post(SESSION, &maki_body(json!([user("hi")])))
        .await;
    assert_eq!(one.status, 200, "{:?}", one.error);
    let body = with_settings(
        maki_body(json!([user("hi"), answer("one"), user("again")])),
        "low",
        32768,
        &["read", "bash"],
    );
    let two = h.sidecar.post(SESSION, &body).await;
    assert_eq!(
        two.blocks(),
        [answer("two")["content"][0].clone()],
        "{:?}",
        two.error
    );
}

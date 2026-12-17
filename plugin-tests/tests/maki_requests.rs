#[path = "../../sidecar/tests/common/mod.rs"]
mod common;

use std::env;
use std::path::Path;

use common::script::{Script, maki_tool};
use common::sidecar::{Sidecar, fake_claude};
use maki_providers::plugin::{self, DeclAuthority, ProviderDecl, ProviderHooks, Registration};
use maki_providers::provider::Provider;
use maki_providers::{
    ContentBlock, Message, Model, RequestOptions, Role, StopReason, StreamResponse, Timeouts,
};
use maki_storage::id::SessionRef;
use serde_json::json;

const SLUG: &str = "claude-agent";
const MODEL: &str = "claude-sonnet-5-5";
const TOKEN_ENV: &str = "MAKI_CLAUDE_AGENT_TEST_TOKEN";
const ROOT_ENV: &str = "MAKI_CLAUDE_AGENT_ROOT";

fn start(script: Script) -> (tempfile::TempDir, Sidecar) {
    if env::var_os(ROOT_ENV).is_none() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        unsafe { env::set_var(ROOT_ENV, root) };
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("script.jsonl");
    script.write(&path);
    let sidecar = Sidecar::start(
        &fake_claude(),
        dir.path(),
        &[("FAKE_CLAUDE_SCRIPT", path.into())],
    );
    (dir, sidecar)
}

/// Registers the declaration the Lua plugin makes, with the token as an API key instead of the auth hook.
fn provider(sidecar: &Sidecar) -> Box<dyn Provider> {
    unsafe { env::set_var(TOKEN_ENV, &sidecar.token) };
    let mut decl: ProviderDecl = serde_json::from_value(json!({
        "slug": SLUG,
        "display_name": "Claude Agent",
        "codec": "anthropic",
        "base_url": sidecar.url,
        "family": "claude",
        "api_key_env": TOKEN_ENV,
        "session_id": {"headers": ["x-maki-session-id"]},
        "models": [{"prefixes": [MODEL], "tier": "medium", "supports_thinking": true}],
    }))
    .unwrap();
    decl.net_hosts = vec!["127.0.0.1".into()];
    plugin::begin_load();
    plugin::register(
        Registration {
            decl,
            hooks: ProviderHooks::default(),
        },
        DeclAuthority::ThirdParty,
        &[SLUG.to_owned()],
    )
    .unwrap();
    plugin::commit_load();
    plugin::create(SLUG, Timeouts::default()).unwrap()
}

async fn turn(
    provider: &dyn Provider,
    session: &SessionRef,
    messages: &[Message],
) -> StreamResponse {
    let model = Model::from_spec(&format!("{SLUG}/{MODEL}")).unwrap();
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    provider
        .stream_message(
            &model,
            messages,
            "You are maki.",
            &json!([maki_tool("read")]),
            &events,
            RequestOptions::default().clamped(&model),
            Some(session),
        )
        .await
        .expect("the sidecar answers maki's request")
}

fn text(response: &StreamResponse) -> String {
    response
        .message
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_conversation_from_maki_stays_on_one_process() {
    let input = json!({"path": "a.txt"});
    let script = Script::default()
        .recv_user(json!([{"type": "text", "text": "read a"}]))
        .handshake()
        .message_start("msg_1")
        .tool_block("msg_1", 0, "toolu_a", input.clone())
        .message_end("tool_use")
        .can_use_tool("perm", "toolu_a", input.clone())
        .tools_call("call", 2, "toolu_a", input)
        .recv_control(
            "call",
            json!({"mcp_response": {"id": 2, "result": {"content": [{"type": "text", "text": "A"}]}}}),
        )
        .answer("msg_2", "done")
        .recv_user(json!([{"type": "text", "text": "again"}]))
        .answer("msg_3", "bye");
    let (_dir, sidecar) = start(script);
    let provider = provider(&sidecar);
    let session = SessionRef::generate();

    let mut messages = vec![Message::user("read a".into())];
    let call = turn(&*provider, &session, &messages).await;
    assert_eq!(call.stop_reason, Some(StopReason::ToolUse));
    messages.push(call.message);
    messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "toolu_a".into(),
            content: "A".into(),
            is_error: false,
            loaded_tools: Vec::new(),
        }],
        ..Default::default()
    });
    let done = turn(&*provider, &session, &messages).await;
    assert_eq!(text(&done), "done");
    messages.push(done.message);
    messages.push(Message::user("again".into()));
    let bye = turn(&*provider, &session, &messages).await;
    assert_eq!(text(&bye), "bye");

    assert_eq!(sidecar.logged("starting claude session"), 1);
    assert_eq!(sidecar.logged("importing history"), 0);
    assert_eq!(sidecar.logged("forking claude session"), 0);
}

#[tokio::test]
async fn maki_reads_short_names_inside_batch() {
    let chunks = [
        r#"{"tool_calls":[{"tool":""#,
        "mcp__ma",
        r#"ki__read","parameters":{"path":"a"}},{"tool":"mcp__maki__things__FindItems","parameters":{}}]}"#,
    ];
    let wrote: serde_json::Value = serde_json::from_str(&chunks.concat()).unwrap();
    let script = Script::default()
        .recv_user(json!([{"type": "text", "text": "batch it"}]))
        .handshake()
        .message_start("msg_1")
        .chunked_tool_block("msg_1", 0, "toolu_b", "mcp__maki__batch", &chunks)
        .message_end("tool_use")
        .can_use_tool("perm", "toolu_b", wrote.clone())
        .tools_call("call", 2, "toolu_b", wrote)
        .recv_control(
            "call",
            json!({"mcp_response": {"id": 2, "result": {"content": [{"type": "text", "text": "A"}]}}}),
        )
        .answer("msg_2", "done");
    let (_dir, sidecar) = start(script);
    let provider = provider(&sidecar);
    let session = SessionRef::generate();

    let mut messages = vec![Message::user("batch it".into())];
    let call = turn(&*provider, &session, &messages).await;
    let calls: Vec<_> = call
        .message
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::ToolUse { name, input, .. } => Some((name.clone(), input.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        calls,
        [(
            "batch".to_owned(),
            json!({"tool_calls": [
                {"tool": "read", "parameters": {"path": "a"}},
                {"tool": "things__FindItems", "parameters": {}},
            ]})
        )]
    );
    messages.push(call.message);
    messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "toolu_b".into(),
            content: "A".into(),
            is_error: false,
            loaded_tools: Vec::new(),
        }],
        ..Default::default()
    });
    let done = turn(&*provider, &session, &messages).await;
    assert_eq!(text(&done), "done");

    assert_eq!(sidecar.logged("starting claude session"), 1);
    assert_eq!(sidecar.logged("forking claude session"), 0);
    assert_eq!(sidecar.logged("importing history"), 0);
}

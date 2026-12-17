use std::path::Path;

use serde_json::{Value, json};

pub const SESSION: &str = "11111111-2222-3333-4444-555555555555";

#[derive(Default)]
pub struct Script(Vec<Value>);

impl Script {
    pub fn step(mut self, step: Value) -> Self {
        self.0.push(step);
        self
    }

    pub fn send(self, event: Value) -> Self {
        self.step(json!({"send": event}))
    }

    pub fn recv(self, pattern: Value) -> Self {
        self.step(json!({"recv": pattern}))
    }

    pub fn stream(self, event: Value) -> Self {
        self.send(json!({"type": "stream_event", "event": event, "session_id": SESSION, "parent_tool_use_id": null}))
    }

    pub fn recv_user(self, content: Value) -> Self {
        self.recv(json!({"type": "user", "message": {"role": "user", "content": content}}))
    }

    pub fn control(self, id: &str, request: Value) -> Self {
        self.send(json!({"type": "control_request", "request_id": id, "request": request}))
    }

    pub fn recv_control(self, id: &str, response: Value) -> Self {
        self.recv(json!({"type": "control_response", "response": {"subtype": "success", "request_id": id, "response": response}}))
    }

    pub fn mcp(self, id: &str, message: Value) -> Self {
        self.control(
            id,
            json!({"subtype": "mcp_message", "server_name": "maki", "message": message}),
        )
    }

    pub fn handshake(self) -> Self {
        self.handshake_with(&["read"])
    }

    pub fn handshake_with(self, tools: &[&str]) -> Self {
        self.mcp("init", json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {}}))
            .recv_control("init", json!({"mcp_response": {"id": 0, "result": {"serverInfo": {"name": "maki"}}}}))
            .mcp("note", json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .recv_control("note", json!({"mcp_response": {"result": {}}}))
            .tools_list("list", 1, tools)
            .send(json!({"type": "system", "subtype": "init", "session_id": SESSION, "model": "claude-sonnet-5-5"}))
    }

    pub fn tools_list(self, id: &str, rpc_id: u64, tools: &[&str]) -> Self {
        let listed: Vec<Value> = tools.iter().map(|name| listed_tool(name)).collect();
        self.mcp(
            id,
            json!({"jsonrpc": "2.0", "id": rpc_id, "method": "tools/list"}),
        )
        .recv_control(
            id,
            json!({"mcp_response": {"id": rpc_id, "result": {"tools": listed}}}),
        )
    }

    pub fn message_start(self, id: &str) -> Self {
        self.stream(json!({"type": "message_start", "message": {
            "id": id, "type": "message", "role": "assistant", "model": "claude-sonnet-5-5", "content": [],
            "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": 10, "output_tokens": 1, "cache_read_input_tokens": 5, "cache_creation_input_tokens": 2},
        }}))
    }

    pub fn recv_held(self, content: Value) -> Self {
        self.recv(json!({"type": "user", "shouldQuery": false, "message": {"role": "user", "content": content}}))
    }

    pub fn held_ack(self) -> Self {
        self.send(json!({"type": "result", "subtype": "success", "is_error": false, "num_turns": 0, "session_id": SESSION, "result": ""}))
    }

    pub fn forked_at(self, uuid: &str) -> Self {
        self.step(json!({"args": ["--resume", "*", "--fork-session", "--resume-session-at", uuid]}))
    }

    pub fn answer(self, id: &str, text: &str) -> Self {
        self.message_start(id)
            .text_block(id, 0, text)
            .message_end("end_turn")
            .result()
    }

    pub fn recv_assistant(self, content: Value) -> Self {
        self.recv(json!({"type": "assistant", "message": {"role": "assistant", "model": "claude-sonnet-5-5", "content": content}}))
    }

    pub fn assistant(self, id: &str, index: u64, block: Value) -> Self {
        self.send(json!({"type": "assistant", "parent_tool_use_id": null, "session_id": SESSION, "uuid": format!("{id}-{index}"), "message": {
            "id": id, "role": "assistant", "model": "claude-sonnet-5-5", "content": [block],
        }}))
    }

    pub fn text_block(self, id: &str, index: u64, text: &str) -> Self {
        self.stream(json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}))
            .stream(json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": text}}))
            .assistant(id, index, json!({"type": "text", "text": text}))
            .stream(json!({"type": "content_block_stop", "index": index}))
    }

    pub fn thinking_block(self, id: &str, index: u64, thinking: &str, signature: &str) -> Self {
        self.stream(json!({"type": "content_block_start", "index": index, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}))
            .stream(json!({"type": "content_block_delta", "index": index, "delta": {"type": "thinking_delta", "thinking": thinking}}))
            .stream(json!({"type": "content_block_delta", "index": index, "delta": {"type": "signature_delta", "signature": signature}}))
            .assistant(id, index, json!({"type": "thinking", "thinking": thinking, "signature": signature}))
            .stream(json!({"type": "content_block_stop", "index": index}))
    }

    pub fn tool_block(self, id: &str, index: u64, tool_id: &str, input: Value) -> Self {
        let text = input.to_string();
        self.chunked_tool_block(id, index, tool_id, "mcp__maki__read", &[&text])
    }

    pub fn chunked_tool_block(
        self,
        id: &str,
        index: u64,
        tool_id: &str,
        name: &str,
        chunks: &[&str],
    ) -> Self {
        let input: Value = serde_json::from_str(&chunks.concat()).expect("chunks form JSON");
        let mut script = self.stream(json!({"type": "content_block_start", "index": index, "content_block": {"type": "tool_use", "id": tool_id, "name": name, "input": {}, "caller": {"type": "direct"}}}));
        for chunk in chunks {
            script = script.stream(json!({"type": "content_block_delta", "index": index, "delta": {"type": "input_json_delta", "partial_json": chunk}}));
        }
        script
            .assistant(id, index, json!({"type": "tool_use", "id": tool_id, "name": name, "input": input, "caller": {"type": "direct"}}))
            .stream(json!({"type": "content_block_stop", "index": index}))
    }

    pub fn message_end(self, stop_reason: &str) -> Self {
        self.stream(json!({"type": "message_delta", "delta": {"stop_reason": stop_reason, "stop_sequence": null}, "usage": {"output_tokens": 7}}))
            .stream(json!({"type": "message_stop"}))
    }

    pub fn result(self) -> Self {
        self.send(json!({"type": "result", "subtype": "success", "is_error": false, "session_id": SESSION, "result": ""}))
    }

    pub fn can_use_tool(self, id: &str, tool_id: &str, input: Value) -> Self {
        self.control(id, json!({"subtype": "can_use_tool", "tool_name": "mcp__maki__read", "input": input, "tool_use_id": tool_id}))
            .recv_control(id, json!({"behavior": "allow", "updatedInput": input}))
    }

    pub fn recv_request(self, id: &str, subtype: &str) -> Self {
        self.recv(
            json!({"type": "control_request", "request_id": id, "request": {"subtype": subtype}}),
        )
    }

    pub fn respond(self, id: &str, response: Value) -> Self {
        self.send(json!({"type": "control_response", "response": {"subtype": "success", "request_id": id, "response": response}}))
    }

    pub fn tools_call(self, id: &str, rpc_id: u64, tool_id: &str, input: Value) -> Self {
        self.mcp(id, json!({"jsonrpc": "2.0", "id": rpc_id, "method": "tools/call", "params": {
            "name": "read", "arguments": input, "_meta": {"claudecode/toolUseId": tool_id, "progressToken": rpc_id},
        }}))
    }

    pub fn write(&self, path: &Path) {
        let lines: Vec<String> = self.0.iter().map(Value::to_string).collect();
        std::fs::write(path, lines.join("\n")).expect("write script");
    }
}

pub fn maki_tool(name: &str) -> Value {
    if name == "read" {
        return json!({
            "name": "read",
            "description": "Read a file.",
            "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]},
        });
    }
    json!({"name": name, "description": format!("The {name} tool."), "input_schema": {"type": "object"}})
}

fn listed_tool(name: &str) -> Value {
    let tool = maki_tool(name);
    json!({
        "name": tool["name"],
        "description": tool["description"],
        "inputSchema": tool["input_schema"],
        "_meta": {"anthropic/maxResultSizeChars": 500000},
    })
}

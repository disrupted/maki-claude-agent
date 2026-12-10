use serde_json::{Value, json};

pub const SERVER: &str = "maki";
pub const PREFIX: &str = "mcp__maki__";
pub const MAX_RESULT_SIZE_CHARS: u64 = 500_000;
pub const CUT_CHARS: usize = 400_000;

pub fn strip_prefix(name: &str) -> &str {
    name.strip_prefix(PREFIX).unwrap_or(name)
}

pub fn initialize(id: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {"listChanged": true}},
            "serverInfo": {"name": SERVER, "version": env!("CARGO_PKG_VERSION")},
        },
    })
}

pub fn tools_list(id: &Value, tools: &[Value]) -> Value {
    let tools: Vec<Value> = tools
        .iter()
        .map(|t| {
            json!({
                "name": t["name"],
                "description": t.get("description").cloned().unwrap_or_default(),
                "inputSchema": t.get("input_schema").cloned().unwrap_or_else(|| json!({"type": "object"})),
                "_meta": {"anthropic/maxResultSizeChars": MAX_RESULT_SIZE_CHARS},
            })
        })
        .collect();
    json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools}})
}

pub fn list_changed() -> Value {
    json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
}

pub fn notification_ack() -> Value {
    json!({"jsonrpc": "2.0", "id": 0, "result": {}})
}

pub fn method_not_found(id: &Value, method: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": -32601, "message": format!("method not found: {method}")},
    })
}

pub fn call_error(id: &Value, text: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {"content": [{"type": "text", "text": text}], "isError": true},
    })
}

pub fn call_result(id: &Value, tool_result: &Value) -> Value {
    let blocks = tool_result["content"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let mut content: Vec<Value> = blocks.iter().map(mcp_block).collect();
    cut_long_text(&mut content);
    let mut result = json!({"content": content});
    if tool_result["is_error"] == true {
        result["isError"] = true.into();
    }
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn mcp_block(block: &Value) -> Value {
    match block["type"].as_str() {
        Some("text") => json!({"type": "text", "text": block["text"]}),
        Some("image") if block["source"]["type"] == "base64" => json!({
            "type": "image",
            "data": block["source"]["data"],
            "mimeType": block["source"]["media_type"],
        }),
        _ => json!({"type": "text", "text": block.to_string()}),
    }
}

/// Keeps the total text under `CUT_CHARS`, so the CLI never swaps the result for a file stub.
pub fn cut_long_text(content: &mut [Value]) {
    let total: usize = content
        .iter()
        .filter_map(|b| b["text"].as_str())
        .map(|t| t.chars().count())
        .sum();
    if total <= CUT_CHARS {
        return;
    }
    let mut budget = CUT_CHARS;
    let mut noted = false;
    for block in content.iter_mut() {
        let Some(text) = block["text"].as_str() else {
            continue;
        };
        let len = text.chars().count();
        if len <= budget {
            budget -= len;
            continue;
        }
        let mut kept: String = text.chars().take(budget).collect();
        budget = 0;
        if !noted {
            kept.push_str(&cut_note(total));
            noted = true;
        }
        block["text"] = kept.into();
    }
}

fn cut_note(total: usize) -> String {
    format!("\n\n[Result cut: showing the first {CUT_CHARS} of {total} characters.]")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_carry_result_size_meta() {
        let list = tools_list(
            &json!(1),
            &[
                json!({"name": "read", "description": "Read", "input_schema": {"type": "object", "properties": {}}}),
            ],
        );
        assert_eq!(
            list["result"]["tools"][0],
            json!({
                "name": "read",
                "description": "Read",
                "inputSchema": {"type": "object", "properties": {}},
                "_meta": {"anthropic/maxResultSizeChars": 500000},
            })
        );
    }

    #[test]
    fn converts_text_image_and_error() {
        let result = call_result(
            &json!(7),
            &json!({"type": "tool_result", "tool_use_id": "t", "is_error": true, "content": [
                {"type": "text", "text": "no"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAA"}},
            ]}),
        );
        assert_eq!(
            result,
            json!({"jsonrpc": "2.0", "id": 7, "result": {"isError": true, "content": [
                {"type": "text", "text": "no"},
                {"type": "image", "data": "AAA", "mimeType": "image/png"},
            ]}})
        );
    }

    #[test]
    fn cuts_text_over_limit_with_note() {
        let mut content = vec![
            json!({"type": "text", "text": "a".repeat(300_000)}),
            json!({"type": "text", "text": "b".repeat(200_000)}),
            json!({"type": "text", "text": "c"}),
        ];
        cut_long_text(&mut content);
        let second = content[1]["text"].as_str().unwrap();
        assert!(second.starts_with(&"b".repeat(100_000)));
        assert!(second.ends_with("[Result cut: showing the first 400000 of 500001 characters.]"));
        assert_eq!(content[0]["text"].as_str().unwrap().len(), 300_000);
        assert_eq!(content[2]["text"], "");
    }

    #[test]
    fn leaves_results_at_limit_alone() {
        let text = "x".repeat(CUT_CHARS);
        let mut content = vec![json!({"type": "text", "text": text.clone()})];
        cut_long_text(&mut content);
        assert_eq!(content[0]["text"], text.as_str());
    }
}

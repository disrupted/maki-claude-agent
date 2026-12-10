use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::anthropic::content;
use crate::mcp;

const HASH_HEX: usize = 32;

#[derive(Debug, Clone, PartialEq)]
pub struct Fingerprint {
    pub message: String,
    pub prefix: String,
}

fn hash(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .take(HASH_HEX / 2)
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn canonical(message: &Value) -> Value {
    let blocks: Vec<Value> = content(message)
        .iter()
        .map(|block| {
            if block["type"] != "tool_result" {
                return block.clone();
            }
            let mut block = block.clone();
            if let Some(content) = block["content"].as_array_mut() {
                mcp::cut_long_text(content);
            }
            block
        })
        .collect();
    json!({"role": message["role"], "content": blocks})
}

pub fn fingerprints(messages: &[Value]) -> Vec<Fingerprint> {
    let mut prefix = String::new();
    messages
        .iter()
        .map(|message| {
            let message = hash(canonical(message).to_string().as_bytes());
            prefix = hash(format!("{prefix}:{message}").as_bytes());
            Fingerprint {
                message,
                prefix: prefix.clone(),
            }
        })
        .collect()
}

/// Replaces tool ids the API would reject, such as ids from other providers.
pub fn tool_id(id: &str) -> String {
    let valid = (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if valid {
        id.to_owned()
    } else {
        format!("toolu_maki_{}", hash(id.as_bytes()))
    }
}

pub fn user_line(blocks: &[Value], query: bool) -> Value {
    let content: Vec<Value> = blocks.iter().map(user_block).collect();
    let mut line = json!({"type": "user", "message": {"role": "user", "content": content}});
    if !query {
        line["shouldQuery"] = false.into();
    }
    line
}

fn user_block(block: &Value) -> Value {
    if block["type"] != "tool_result" {
        return block.clone();
    }
    let mut result: Vec<Value> = content(block).iter().map(result_block).collect();
    mcp::cut_long_text(&mut result);
    let mut out = Map::new();
    out.insert("type".into(), "tool_result".into());
    out.insert(
        "tool_use_id".into(),
        tool_id(block["tool_use_id"].as_str().unwrap_or_default()).into(),
    );
    out.insert("content".into(), result.into());
    if block["is_error"] == true {
        out.insert("is_error".into(), true.into());
    }
    Value::Object(out)
}

fn result_block(block: &Value) -> Value {
    match block["type"].as_str() {
        Some("text") => json!({"type": "text", "text": block["text"]}),
        Some("image") if block["source"]["type"] == "base64" => {
            json!({"type": "image", "source": block["source"]})
        }
        _ => json!({"type": "text", "text": block.to_string()}),
    }
}

/// `signed` keeps thinking blocks with their signatures, otherwise thinking becomes plain text.
pub fn assistant_line(message: &Value, model: &str, signed: bool) -> Option<Value> {
    let blocks: Vec<Value> = content(message)
        .iter()
        .filter_map(|block| assistant_block(block, signed))
        .collect();
    if blocks.is_empty() {
        return None;
    }
    Some(
        json!({"type": "assistant", "message": {"role": "assistant", "model": model, "content": blocks}}),
    )
}

fn assistant_block(block: &Value, signed: bool) -> Option<Value> {
    match block["type"].as_str() {
        Some("tool_use") => Some(json!({
            "type": "tool_use",
            "id": tool_id(block["id"].as_str().unwrap_or_default()),
            "name": format!("{}{}", mcp::PREFIX, block["name"].as_str().unwrap_or_default()),
            "input": block["input"],
        })),
        Some("thinking")
            if signed && block["signature"].as_str().is_some_and(|s| !s.is_empty()) =>
        {
            Some(block.clone())
        }
        Some("thinking") => block["thinking"]
            .as_str()
            .filter(|t| !t.is_empty())
            .map(|t| json!({"type": "text", "text": t})),
        Some("redacted_thinking") => signed.then(|| block.clone()),
        _ => Some(block.clone()),
    }
}

pub fn has_signed_thinking(message: &Value) -> bool {
    content(message).iter().any(|b| {
        b["type"] == "redacted_thinking"
            || (b["type"] == "thinking" && b["signature"].as_str().is_some_and(|s| !s.is_empty()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> Value {
        json!({"role": "user", "content": [{"type": "text", "text": text}]})
    }

    #[test]
    fn prefix_chains_every_message() {
        let a = fingerprints(&[user("a"), user("b")]);
        let b = fingerprints(&[user("x"), user("b")]);
        assert_eq!(a[1].message, b[1].message);
        assert_ne!(a[1].prefix, b[1].prefix);
        assert_eq!(a[0], fingerprints(&[user("a")])[0]);
        assert_eq!(a[0].prefix.len(), HASH_HEX);
    }

    #[test]
    fn long_results_fingerprint_what_the_model_sees() {
        let result = |tail: &str| {
            let text = format!("{}{tail}", "x".repeat(mcp::CUT_CHARS));
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": [{"type": "text", "text": text}]}]})
        };
        assert_eq!(fingerprints(&[result("ab")]), fingerprints(&[result("cd")]));
        assert_ne!(
            fingerprints(&[result("ab")]),
            fingerprints(&[result("abc")])
        );
    }

    #[test]
    fn foreign_tool_ids_are_replaced_stably() {
        assert_eq!(tool_id("toolu_01AbC-x"), "toolu_01AbC-x");
        let id = tool_id("call:42/openai");
        assert!(id.starts_with("toolu_maki_"));
        assert_eq!(id, tool_id("call:42/openai"));
        assert_eq!(
            tool_id(&"a".repeat(65)).len(),
            "toolu_maki_".len() + HASH_HEX
        );
    }

    #[test]
    fn user_line_holds_or_queries() {
        let blocks = [
            json!({"type": "tool_result", "tool_use_id": "t", "content": [
                {"type": "text", "text": "ok", "citations": []},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA"}},
            ]}),
        ];
        assert_eq!(
            user_line(&blocks, false),
            json!({"type": "user", "shouldQuery": false, "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t", "content": [
                    {"type": "text", "text": "ok"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA"}},
                ]},
            ]}})
        );
        assert!(user_line(&blocks, true).get("shouldQuery").is_none());
    }

    #[test]
    fn assistant_line_prefixes_tools_and_gates_signatures() {
        let message = json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "hmm", "signature": "c2ln"},
            {"type": "redacted_thinking", "data": "xyz"},
            {"type": "text", "text": "reading"},
            {"type": "tool_use", "id": "t1", "name": "read", "input": {"path": "a"}},
        ]});
        assert!(has_signed_thinking(&message));
        let signed = assistant_line(&message, "m", true).unwrap();
        assert_eq!(signed["message"]["model"], "m");
        assert_eq!(signed["message"]["content"][0]["signature"], "c2ln");
        assert_eq!(signed["message"]["content"][3]["name"], "mcp__maki__read");
        let plain = assistant_line(&message, "m", false).unwrap();
        assert_eq!(
            plain["message"]["content"],
            json!([
                {"type": "text", "text": "hmm"},
                {"type": "text", "text": "reading"},
                {"type": "tool_use", "id": "t1", "name": "mcp__maki__read", "input": {"path": "a"}},
            ])
        );
        let only_redacted =
            json!({"role": "assistant", "content": [{"type": "redacted_thinking", "data": "x"}]});
        assert!(assistant_line(&only_redacted, "m", false).is_none());
    }
}

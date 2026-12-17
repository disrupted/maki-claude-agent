//! The model sometimes names tools inside a tool's input, such as maki's `batch`, by their MCP names, which maki can't resolve.

use serde_json::Value;

use crate::mcp::PREFIX;

const KEY: &str = "tool";

pub fn strip(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                match item {
                    Value::String(name) if key == KEY => {
                        if let Some(rest) = name.strip_prefix(PREFIX) {
                            *name = rest.to_owned();
                        }
                    }
                    _ => strip(item),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(strip),
        _ => {}
    }
}

#[derive(Default)]
pub struct Rewriter {
    in_string: bool,
    escaped: bool,
    plain_string: bool,
    text: String,
    key_closed: bool,
    after_key: bool,
    matched: Option<usize>,
    held: String,
}

impl Rewriter {
    pub fn push(&mut self, chunk: &str) -> String {
        let mut out = String::with_capacity(chunk.len());
        for c in chunk.chars() {
            if self.in_string {
                self.string_char(c, &mut out);
            } else {
                self.structural_char(c, &mut out);
            }
        }
        out
    }

    pub fn finish(&mut self) -> String {
        self.matched = None;
        std::mem::take(&mut self.held)
    }

    fn string_char(&mut self, c: char, out: &mut String) {
        if let Some(n) = self.matched {
            if PREFIX[n..].starts_with(c) && c != '\\' && c != '"' {
                self.held.push(c);
                if n + 1 == PREFIX.len() {
                    self.held.clear();
                    self.matched = None;
                } else {
                    self.matched = Some(n + 1);
                }
                return;
            }
            out.push_str(&self.held);
            self.held.clear();
            self.matched = None;
        }
        out.push(c);
        if self.escaped {
            self.escaped = false;
        } else if c == '\\' {
            self.escaped = true;
            self.plain_string = false;
        } else if c == '"' {
            self.in_string = false;
            self.key_closed = self.plain_string && self.text == KEY;
        } else if self.text.len() <= KEY.len() {
            self.text.push(c);
        }
    }

    fn structural_char(&mut self, c: char, out: &mut String) {
        out.push(c);
        match c {
            '"' => {
                self.in_string = true;
                self.plain_string = true;
                self.text.clear();
                if self.after_key {
                    self.matched = Some(0);
                }
                self.after_key = false;
                self.key_closed = false;
            }
            ':' => {
                self.after_key = self.key_closed;
                self.key_closed = false;
            }
            c if c.is_whitespace() => {}
            _ => {
                self.after_key = false;
                self.key_closed = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn rewritten(input: &Value) -> Value {
        let mut expected = input.clone();
        strip(&mut expected);
        expected
    }

    fn streamed(chunks: &[&str]) -> String {
        let mut rewriter = Rewriter::default();
        let mut out: String = chunks.iter().map(|c| rewriter.push(c)).collect();
        out.push_str(&rewriter.finish());
        out
    }

    fn inputs() -> Vec<Value> {
        vec![
            json!({"tool_calls": [
                {"tool": "mcp__maki__read", "parameters": {"path": "a"}},
                {"tool": "grep", "pattern": "mcp__maki__read"},
                {"tool": "mcp__maki__things__FindItems", "query": "x"},
            ]}),
            json!({"tool_calls": [{"tool": "mcp__mak", "path": "mcp__maki__"}]}),
            json!({"tool_calls": [{"tool": "mcp__maki__", "note": "say \"tool\": \"mcp__maki__read\""}]}),
            json!({"tool_calls": [{"tool": ["mcp__maki__read"], "x\"tool": "mcp__maki__read"}]}),
            json!({"tool_calls": [{"tool": "mcp__maki__task", "parameters": {"prompt": "é ü 漢 \\ mcp__maki__"}}]}),
        ]
    }

    #[test]
    fn strips_only_tool_members() {
        let mut input = inputs().remove(0);
        strip(&mut input);
        assert_eq!(
            input,
            json!({"tool_calls": [
                {"tool": "read", "parameters": {"path": "a"}},
                {"tool": "grep", "pattern": "mcp__maki__read"},
                {"tool": "things__FindItems", "query": "x"},
            ]})
        );
    }

    #[test]
    fn streaming_matches_the_parsed_rule_at_every_split() {
        for input in inputs() {
            for text in [
                input.to_string(),
                serde_json::to_string_pretty(&input).unwrap(),
            ] {
                let whole: Value = serde_json::from_str(&streamed(&[&text])).unwrap();
                assert_eq!(whole, rewritten(&input), "{text}");
                let chars: Vec<String> = text.chars().map(String::from).collect();
                let refs: Vec<&str> = chars.iter().map(String::as_str).collect();
                let by_char: Value = serde_json::from_str(&streamed(&refs)).unwrap();
                assert_eq!(by_char, rewritten(&input), "{text}");
                for (at, _) in text.char_indices() {
                    let (a, b) = text.split_at(at);
                    let split: Value = serde_json::from_str(&streamed(&[a, b])).unwrap();
                    assert_eq!(split, rewritten(&input), "split at {at}: {text}");
                }
            }
        }
    }

    #[test]
    fn holds_back_only_a_possible_prefix() {
        let mut rewriter = Rewriter::default();
        assert_eq!(
            rewriter.push(r#"{"tool_calls":[{"tool":"mcp__ma"#),
            r#"{"tool_calls":[{"tool":""#
        );
        assert_eq!(
            rewriter.push(r#"ki__read","path":"a"}]}"#),
            r#"read","path":"a"}]}"#
        );
        assert_eq!(rewriter.push(r#"{"tool":"mcp_x"}"#), r#"{"tool":"mcp_x"}"#);
        assert_eq!(rewriter.finish(), "");
    }

    #[test]
    fn finish_returns_what_an_unfinished_input_held() {
        let mut rewriter = Rewriter::default();
        assert_eq!(rewriter.push(r#"{"tool":"mcp"#), r#"{"tool":""#);
        assert_eq!(rewriter.finish(), "mcp");
    }
}

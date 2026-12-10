use axum::Json;
use axum::http::StatusCode;
use axum::response::sse::Event;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    pub status: StatusCode,
    pub kind: &'static str,
    pub message: String,
}

impl ApiError {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            kind: "invalid_request_error",
            message: message.into(),
        }
    }

    pub fn auth() -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            kind: "authentication_error",
            message: "invalid sidecar token".into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            kind: "api_error",
            message: message.into(),
        }
    }

    /// A failure of the claude process itself. maki retries every 5xx without limit, so this one is a 403, which it shows instead.
    pub fn process(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            kind: "permission_error",
            message: message.into(),
        }
    }

    pub fn billing(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::PAYMENT_REQUIRED,
            kind: "billing_error",
            message: message.into(),
        }
    }

    pub fn from_cli(status: Option<u64>, message: &str) -> Self {
        if is_usage_credit_refusal(message) {
            return Self::billing(format!(
                "Claude billing: Anthropic didn't accept this request on the plan limits and would charge it to usage credits. The plan limit may be used up, or Anthropic counted the request as third-party app usage. Claude Agent doesn't retry it. Original error: {message}"
            ));
        }
        let Some(status) = status else {
            return Self::process(message);
        };
        let (code, kind) = match status {
            401 => (StatusCode::UNAUTHORIZED, "authentication_error"),
            402 => (StatusCode::PAYMENT_REQUIRED, "billing_error"),
            403 => (StatusCode::FORBIDDEN, "permission_error"),
            404 => (StatusCode::NOT_FOUND, "not_found_error"),
            413 => (StatusCode::PAYLOAD_TOO_LARGE, "request_too_large"),
            429 => (StatusCode::TOO_MANY_REQUESTS, "rate_limit_error"),
            529 => (
                StatusCode::from_u16(529).expect("valid status"),
                "overloaded_error",
            ),
            500.. => (StatusCode::INTERNAL_SERVER_ERROR, "api_error"),
            _ => (StatusCode::BAD_REQUEST, "invalid_request_error"),
        };
        let message = if status == 401 {
            format!("{message}. Sign in again with `claude auth login`.")
        } else {
            message.to_owned()
        };
        Self {
            status: code,
            kind,
            message,
        }
    }

    pub fn body(&self) -> Value {
        json!({"type": "error", "error": {"type": self.kind, "message": self.message}})
    }

    pub fn sse(&self) -> Event {
        Event::default()
            .event("error")
            .data(self.body().to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body())).into_response()
    }
}

const USAGE_CREDIT_REFUSALS: &[&str] = &[
    "third-party apps now draw from your extra usage",
    "out of extra usage",
    "draw from your usage credits",
    "draws from your usage credits",
];

fn is_usage_credit_refusal(message: &str) -> bool {
    let message = message.to_lowercase();
    USAGE_CREDIT_REFUSALS.iter().any(|r| message.contains(r))
}

pub fn sse_event(event: &Value) -> Event {
    let kind = event["type"].as_str().unwrap_or("message");
    Event::default().event(kind).data(event.to_string())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub model: String,
    pub system: String,
    pub tools: Vec<Value>,
    pub effort: Option<String>,
    pub max_tokens: Option<u64>,
    pub display: Display,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Display {
    #[default]
    Summarized,
    Updates,
}

impl Display {
    fn parse(thinking: Option<&Value>) -> Self {
        match thinking.and_then(|t| t["display"].as_str()) {
            Some("updates") => Self::Updates,
            _ => Self::Summarized,
        }
    }

    /// The CLI's `omitted` asks the API for `updates` on models that write progress updates.
    pub fn cli_flag(self) -> &'static str {
        match self {
            Self::Summarized => "summarized",
            Self::Updates => "omitted",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnRequest {
    pub config: Config,
    pub messages: Vec<Value>,
}

impl TurnRequest {
    pub fn parse(body: Value) -> Result<Self, ApiError> {
        let Value::Object(mut body) = body else {
            return Err(ApiError::invalid("body must be a JSON object"));
        };
        if body.get("stream") != Some(&Value::Bool(true)) {
            return Err(ApiError::invalid("only streaming requests are supported"));
        }
        let model = match body.remove("model") {
            Some(Value::String(model)) if !model.is_empty() => model,
            _ => return Err(ApiError::invalid("model is required")),
        };
        let system = match body.remove("system") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(text)) => text,
            Some(Value::Array(blocks)) => blocks
                .iter()
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n\n"),
            Some(_) => return Err(ApiError::invalid("system must be a string or text blocks")),
        };
        let tools = match body.remove("tools") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(tools)) => tools.into_iter().map(strip_cache_control).collect(),
            Some(_) => return Err(ApiError::invalid("tools must be an array")),
        };
        let effort = body
            .get("output_config")
            .and_then(|c| c["effort"].as_str())
            .map(str::to_owned);
        let display = Display::parse(body.get("thinking"));
        let max_tokens = match body.get("max_tokens") {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_u64() {
                Some(n) if n > 0 => Some(n),
                _ => return Err(ApiError::invalid("max_tokens must be a positive integer")),
            },
        };
        let messages = match body.remove("messages") {
            Some(Value::Array(messages)) if !messages.is_empty() => messages
                .into_iter()
                .map(normalize_message)
                .collect::<Result<Vec<_>, _>>()?,
            _ => return Err(ApiError::invalid("messages must be a non-empty array")),
        };
        Ok(Self {
            config: Config {
                model,
                system,
                tools,
                effort,
                max_tokens,
                display,
            },
            messages,
        })
    }
}

fn strip_cache_control(value: Value) -> Value {
    match value {
        Value::Object(mut map) => {
            map.remove("cache_control");
            Value::Object(map)
        }
        other => other,
    }
}

fn text_blocks(content: Value) -> Vec<Value> {
    match content {
        Value::String(text) => vec![json!({"type": "text", "text": text})],
        Value::Array(blocks) => blocks,
        Value::Null => Vec::new(),
        other => vec![other],
    }
}

pub fn normalize_message(message: Value) -> Result<Value, ApiError> {
    let Value::Object(mut message) = message else {
        return Err(ApiError::invalid("message must be an object"));
    };
    let role = match message.remove("role") {
        Some(Value::String(role)) if role == "user" || role == "assistant" => role,
        _ => return Err(ApiError::invalid("message role must be user or assistant")),
    };
    let content = text_blocks(message.remove("content").unwrap_or(Value::Null))
        .into_iter()
        .map(normalize_block)
        .collect::<Vec<_>>();
    Ok(json!({"role": role, "content": content}))
}

pub fn normalize_block(block: Value) -> Value {
    let Value::Object(mut block) = block else {
        return block;
    };
    block.remove("cache_control");
    block.remove("caller");
    if block.get("citations") == Some(&Value::Null) {
        block.remove("citations");
    }
    if block.get("type").and_then(Value::as_str) == Some("tool_result") {
        let content = text_blocks(block.remove("content").unwrap_or(Value::Null))
            .into_iter()
            .map(normalize_block)
            .collect();
        block.insert("content".into(), Value::Array(content));
        if block.get("is_error") == Some(&Value::Bool(false)) {
            block.remove("is_error");
        }
    }
    Value::Object(block)
}

pub fn content(message: &Value) -> &[Value] {
    message["content"].as_array().map_or(&[], Vec::as_slice)
}

pub fn is_tool_result(block: &Value) -> bool {
    block["type"] == "tool_result"
}

pub fn assistant_message(blocks: Vec<Value>) -> Value {
    let mut map = Map::new();
    map.insert("role".into(), "assistant".into());
    map.insert(
        "content".into(),
        Value::Array(blocks.into_iter().map(normalize_block).collect()),
    );
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(messages: Value) -> Value {
        json!({
            "model": "claude-sonnet-5-5",
            "stream": true,
            "max_tokens": 32768,
            "system": [{"type": "text", "text": "be brief", "cache_control": {"type": "ephemeral"}}],
            "tools": [{"name": "read", "description": "Read", "input_schema": {"type": "object"}, "cache_control": {"type": "ephemeral"}}],
            "output_config": {"effort": "low"},
            "messages": messages,
        })
    }

    #[test]
    fn parses_maki_request() {
        let req = TurnRequest::parse(body(json!([{"role": "user", "content": "hi"}]))).unwrap();
        assert_eq!(req.config.model, "claude-sonnet-5-5");
        assert_eq!(req.config.system, "be brief");
        assert_eq!(req.config.effort.as_deref(), Some("low"));
        assert_eq!(req.config.max_tokens, Some(32768));
        assert_eq!(req.config.display, Display::Summarized);
        assert_eq!(
            req.config.tools,
            vec![
                json!({"name": "read", "description": "Read", "input_schema": {"type": "object"}})
            ]
        );
        assert_eq!(
            req.messages,
            vec![json!({"role": "user", "content": [{"type": "text", "text": "hi"}]})]
        );
    }

    #[test]
    fn normalization_ignores_cache_control_and_string_content() {
        let a = normalize_message(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": "ok", "cache_control": {"type": "ephemeral"}}
        ]}))
        .unwrap();
        let b = normalize_message(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "is_error": false, "content": [{"type": "text", "text": "ok"}]}
        ]}))
        .unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn normalization_ignores_the_caller_maki_drops() {
        let tool_use = json!({"type": "tool_use", "id": "t1", "name": "read", "input": {}});
        let mut from_claude = tool_use.clone();
        from_claude["caller"] = json!({"type": "direct"});
        assert_eq!(
            assistant_message(vec![from_claude]),
            normalize_message(json!({"role": "assistant", "content": [tool_use]})).unwrap()
        );
    }

    #[test]
    fn rejects_non_streaming() {
        let mut b = body(json!([{"role": "user", "content": "hi"}]));
        b["stream"] = json!(false);
        assert_eq!(
            TurnRequest::parse(b).unwrap_err().kind,
            "invalid_request_error"
        );
    }

    #[test]
    fn cli_errors_keep_the_api_status() {
        let kind = |status, text| ApiError::from_cli(status, text).kind;
        assert_eq!(
            kind(Some(429), "API Error: Request rejected (429)"),
            "rate_limit_error"
        );
        assert_eq!(
            kind(Some(529), "API Error: 529 overloaded"),
            "overloaded_error"
        );
        assert_eq!(kind(Some(503), "API Error: 503"), "api_error");
        assert_eq!(
            kind(Some(400), "API Error: 400 prompt is too long"),
            "invalid_request_error"
        );
        assert_eq!(
            kind(Some(401), "Failed to authenticate"),
            "authentication_error"
        );
        assert_eq!(kind(None, "claude exited"), "permission_error");
        let refused = ApiError::from_cli(
            Some(400),
            "API Error: Third-party apps now draw from your extra usage, not your plan limits.",
        );
        assert_eq!(refused.kind, "billing_error");
        assert!(refused.message.starts_with("Claude billing:"));
    }

    #[test]
    fn error_body_is_anthropic_format() {
        assert_eq!(
            ApiError::internal("boom").body(),
            json!({"type": "error", "error": {"type": "api_error", "message": "boom"}})
        );
    }
}

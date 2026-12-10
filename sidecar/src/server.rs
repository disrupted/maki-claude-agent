use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::HeaderMap;
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::Value;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use crate::anthropic::{ApiError, TurnRequest, sse_event};
use crate::process::Out;
use crate::registry::Registry;

pub const SESSION_HEADER: &str = "x-maki-session-id";
const BODY_LIMIT: usize = 512 * 1024 * 1024;
const PING_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct AppState {
    pub registry: Arc<Registry>,
    pub token: Arc<str>,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/v1/messages", post(messages))
        .route("/v1/models", get(models))
        .route("/usage", get(usage))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .route_layer(middleware::from_fn_with_state(state.clone(), auth))
        .with_state(state)
}

async fn auth(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    let bearer = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let api_key = headers.get("x-api-key").and_then(|v| v.to_str().ok());
    if bearer.or(api_key) == Some(&*state.token) {
        next.run(req).await
    } else {
        ApiError::auth().into_response()
    }
}

async fn models(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    state.registry.models().await.map(Json)
}

async fn usage(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    state.registry.usage().await.map(Json)
}

async fn messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let session = headers
        .get(SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| ApiError::invalid(format!("missing {SESSION_HEADER} header")))?;
    let body = serde_json::from_slice(&body)
        .map_err(|err| ApiError::invalid(format!("body is not JSON: {err}")))?;
    let req = TurnRequest::parse(body)?;
    let rx = state.registry.turn(session, req).await?;
    let stream = ReceiverStream::new(rx).map(|out| {
        Ok::<_, Infallible>(match out {
            Out::Event(event) => sse_event(&event),
            Out::Error(err) => err.sse(),
        })
    });
    Ok(Sse::new(stream).keep_alive(keep_alive()).into_response())
}

/// maki's read timeout runs until the first byte, and a dropped connection only shows when something is written, so the stream starts at once and pings while the CLI is quiet.
fn keep_alive() -> KeepAlive {
    KeepAlive::new()
        .interval(PING_INTERVAL)
        .event(Event::default().event("ping").data(r#"{"type":"ping"}"#))
}

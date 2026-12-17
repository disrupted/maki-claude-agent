use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tracing::warn;

use crate::anthropic::ApiError;
use crate::process;

const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const USAGE_ID: &str = "usage";
const MODELS_ID: &str = "models";
const PROBE_ARGS: &[&str] = &[
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--strict-mcp-config",
    "--setting-sources",
    "",
    "--disable-slash-commands",
    "--no-chrome",
    "--tools",
    "",
    "--no-session-persistence",
];
const UNAVAILABLE: &str = "Claude didn't report them, try again in a minute";
const LABEL_SESSION: &str = "5-hour";
const LABEL_WEEK: &str = "Weekly";
const WINDOWS: &[(&str, &str)] = &[
    ("five_hour", LABEL_SESSION),
    ("seven_day", LABEL_WEEK),
    ("seven_day_sonnet", "Weekly (Sonnet)"),
    ("seven_day_opus", "Weekly (Opus)"),
];
const SCOPED_WINDOW: &str = "seven_day_overage_included";

pub struct Probe {
    pub claude: PathBuf,
    pub cwd: PathBuf,
}

pub struct Account {
    probe: Probe,
    state: Mutex<State>,
    probing: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct State {
    models: Option<Value>,
    usage: Option<(Instant, Value)>,
    asked: Option<Instant>,
    last_empty: bool,
    plan: Option<String>,
    scoped_model: Option<String>,
    windows: HashMap<String, (Instant, Value)>,
}

impl Account {
    pub fn new(probe: Probe) -> Self {
        Self {
            probe,
            state: Mutex::default(),
            probing: tokio::sync::Mutex::default(),
        }
    }

    pub fn rate_limit(&self, info: &Value) {
        let mut state = self.state.lock().unwrap();
        let Some(windows) = info["unifiedWindows"].as_object() else {
            return;
        };
        let now = Instant::now();
        for (kind, window) in windows {
            state.windows.insert(kind.clone(), (now, window.clone()));
        }
    }

    /// Keeps the previous limits when this answer has none, which happens while Anthropic's usage endpoint refuses the CLI.
    pub fn record_usage(&self, usage: Value) {
        let mut state = self.state.lock().unwrap();
        state.asked = Some(Instant::now());
        if let Some(plan) = usage["subscription_type"].as_str() {
            state.plan = Some(plan_name(plan));
        }
        if let Some(names) = scoped_models(&usage["rate_limits"]) {
            state.scoped_model = match names.as_slice() {
                [name] => Some((*name).to_owned()),
                _ => None,
            };
        }
        state.last_empty = !has_limits(&usage);
        if !state.last_empty {
            state.usage = Some((Instant::now(), usage));
        } else {
            warn!(
                available = %usage["rate_limits_available"],
                "claude answered get_usage without limits"
            );
        }
    }

    pub fn asked_age(&self) -> Option<Duration> {
        self.state.lock().unwrap().asked.map(|at| at.elapsed())
    }

    /// True before the first answer and after an answer without limits.
    pub fn lacks_limits(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.asked.is_none() || state.last_empty
    }

    /// The limits in maki's `fetch_usage` shape, with rate limit events newer than the last `get_usage` applied.
    pub fn usage(&self) -> Option<Value> {
        let state = self.state.lock().unwrap();
        let since = state.usage.as_ref().map(|(at, _)| *at);
        let newer: HashMap<&str, &Value> = state
            .windows
            .iter()
            .filter(|(_, (at, _))| since.is_none_or(|since| *at > since))
            .map(|(kind, (_, window))| (kind.as_str(), window))
            .collect();
        let mut view = if state.usage.is_none() && newer.is_empty() {
            state.asked?;
            json!({"limits": [{"label": "Limits", "detail": UNAVAILABLE}]})
        } else {
            usage_view(
                state.usage.as_ref().map(|(_, u)| u),
                &newer,
                state.scoped_model.as_deref(),
            )
        };
        if let Some(plan) = &state.plan {
            view["plan"] = plan.clone().into();
        }
        Some(view)
    }

    pub fn models(&self) -> Option<Value> {
        self.state.lock().unwrap().models.clone()
    }

    /// Starts one short `claude` process for `get_usage` and `initialize`, unless `done` says another probe already ran.
    pub async fn probe(&self, done: impl Fn(&Self) -> bool) -> Result<(), ApiError> {
        let _guard = self.probing.lock().await;
        if done(self) {
            return Ok(());
        }
        let mut answers = tokio::time::timeout(PROBE_TIMEOUT, probe(&self.probe))
            .await
            .map_err(|_| ApiError::internal("claude didn't answer the account probe in time"))?
            .map_err(ApiError::internal)?;
        if let Some(usage) = answers.remove(USAGE_ID) {
            self.record_usage(usage);
        }
        if let Some(init) = answers.remove(MODELS_ID) {
            self.state.lock().unwrap().models = Some(models_view(&init));
        }
        Ok(())
    }
}

async fn probe(settings: &Probe) -> Result<HashMap<&'static str, Value>, String> {
    let mut cmd = process::base_command(&settings.claude, &settings.cwd);
    cmd.args(PROBE_ARGS).stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|err| process::start_error(&settings.claude, &err))?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let mut requests = String::new();
    for (id, subtype) in [(USAGE_ID, "get_usage"), (MODELS_ID, "initialize")] {
        let line =
            json!({"type": "control_request", "request_id": id, "request": {"subtype": subtype}});
        requests.push_str(&format!("{line}\n"));
    }
    stdin
        .write_all(requests.as_bytes())
        .await
        .map_err(|err| format!("writing to claude failed: {err}"))?;
    let mut lines = BufReader::new(stdout).lines();
    let mut answers = HashMap::new();
    let mut errors = Vec::new();
    let mut open: HashSet<&str> = [USAGE_ID, MODELS_ID].into();
    while !open.is_empty() {
        let Ok(Some(line)) = lines.next_line().await else {
            break;
        };
        let Ok(event) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if event["type"] != "control_response" {
            continue;
        }
        let response = &event["response"];
        let Some(id) = open
            .iter()
            .copied()
            .find(|id| response["request_id"] == *id)
        else {
            continue;
        };
        open.remove(id);
        match response["subtype"].as_str() {
            Some("success") => {
                answers.insert(id, response["response"].clone());
            }
            _ => errors.push(format!("{id}: {}", response["error"])),
        }
    }
    drop(stdin);
    let _ = child.kill().await;
    if answers.is_empty() {
        let detail = if errors.is_empty() {
            "claude exited".to_owned()
        } else {
            errors.join(", ")
        };
        return Err(format!("the account probe failed: {detail}"));
    }
    Ok(answers)
}

pub fn models_view(init: &Value) -> Value {
    let mut seen = HashSet::new();
    let data: Vec<Value> = init["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["value"] != "default")
        .filter_map(|m| {
            let id = m["resolvedModel"].as_str().or(m["value"].as_str())?;
            seen.insert(id.to_owned()).then(|| {
                json!({
                    "type": "model",
                    "id": id,
                    "display_name": m["displayName"],
                    "effort_levels": m["supportedEffortLevels"],
                    "thinking_off": m["supportsThinkingOff"],
                })
            })
        })
        .collect();
    json!({"data": data})
}

fn limit(label: impl Into<String>, percent: f64, reset_at: Value) -> Value {
    let mut limit = Map::new();
    limit.insert("label".into(), label.into().into());
    limit.insert(
        "percentage".into(),
        (percent.round().max(0.0) as u64).into(),
    );
    if !reset_at.is_null() {
        limit.insert("reset_at".into(), reset_at);
    }
    limit.into()
}

fn limit_label(limit: &Value) -> String {
    match limit["kind"].as_str() {
        Some("session") => LABEL_SESSION.into(),
        Some("weekly_all") => LABEL_WEEK.into(),
        Some("weekly_scoped") => match limit["scope"]["model"]["display_name"].as_str() {
            Some(name) => scoped_label(name),
            None => "Weekly".into(),
        },
        Some(other) => other.into(),
        None => "Limit".into(),
    }
}

fn scoped_label(model: &str) -> String {
    format!("Weekly ({model})")
}

/// The models with their own weekly limit, or `None` when the answer doesn't say, as in answers built from response headers.
fn scoped_models(rate_limits: &Value) -> Option<Vec<&str>> {
    let rows = rate_limits["limits"].as_array();
    let scoped = rate_limits["model_scoped"].as_array();
    if rows.is_none() && scoped.is_none() {
        return None;
    }
    let mut names: Vec<&str> = rows
        .into_iter()
        .flatten()
        .filter(|l| l["kind"] == "weekly_scoped")
        .filter_map(|l| l["scope"]["model"]["display_name"].as_str())
        .chain(
            scoped
                .into_iter()
                .flatten()
                .filter_map(|m| m["display_name"].as_str()),
        )
        .collect();
    names.sort_unstable();
    names.dedup();
    Some(names)
}

fn spent(amount: f64, exponent: Option<u64>, currency: Option<&str>) -> String {
    let amount = amount / 10f64.powi(exponent.unwrap_or(2) as i32);
    match currency {
        None | Some("USD") => format!("${amount:.2} spent"),
        Some(currency) => format!("{amount:.2} {currency} spent"),
    }
}

fn credits(limits: &Value) -> Option<Value> {
    let spend = &limits["spend"];
    let extra = &limits["extra_usage"];
    let (percent, detail) = if spend["enabled"] == true {
        let used = &spend["used"];
        let detail = used["amount_minor"]
            .as_f64()
            .map(|amount| spent(amount, used["exponent"].as_u64(), used["currency"].as_str()));
        (spend["percent"].as_f64().unwrap_or_default(), detail)
    } else if extra["is_enabled"] == true {
        let detail = extra["used_credits"].as_f64().map(|amount| {
            spent(
                amount,
                extra["decimal_places"].as_u64(),
                extra["currency"].as_str(),
            )
        });
        (extra["utilization"].as_f64()?, detail)
    } else {
        return None;
    };
    let mut limit = limit("Usage credits", percent, Value::Null);
    if let Some(detail) = detail {
        limit["detail"] = detail.into();
    }
    Some(limit)
}

fn plan_name(plan: &str) -> String {
    let mut chars = plan.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn has_limits(usage: &Value) -> bool {
    !usage_view(Some(usage), &HashMap::new(), None)["limits"]
        .as_array()
        .is_none_or(Vec::is_empty)
}

/// Rate limit events name no model for the per-model window, so it takes `scoped_model` from an earlier answer.
fn usage_view(
    usage: Option<&Value>,
    newer: &HashMap<&str, &Value>,
    scoped_model: Option<&str>,
) -> Value {
    let null = Value::Null;
    let rate_limits = usage.map_or(&null, |u| &u["rate_limits"]);
    let mut limits: Vec<Value> = rate_limits["limits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| {
            Some(limit(
                limit_label(l),
                l["percent"].as_f64()?,
                l["resets_at"].clone(),
            ))
        })
        .collect();
    if limits.is_empty() {
        limits.extend(WINDOWS.iter().filter_map(|(kind, label)| {
            let window = &rate_limits[*kind];
            Some(limit(
                *label,
                window["utilization"].as_f64()?,
                window["resets_at"].clone(),
            ))
        }));
        limits.extend(
            rate_limits["model_scoped"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| {
                    Some(limit(
                        scoped_label(m["display_name"].as_str()?),
                        m["utilization"].as_f64()?,
                        m["resets_at"].clone(),
                    ))
                }),
        );
    }
    let windows = WINDOWS
        .iter()
        .map(|(kind, label)| (*kind, (*label).to_owned()))
        .chain(scoped_model.map(|model| (SCOPED_WINDOW, scoped_label(model))));
    for (kind, label) in windows {
        let Some(window) = newer.get(kind) else {
            continue;
        };
        let Some(fraction) = window["utilization"].as_f64() else {
            continue;
        };
        let reset_at = window["resetsAt"]
            .as_u64()
            .map_or(Value::Null, |secs| (secs * 1000).into());
        let updated = limit(label.as_str(), fraction * 100.0, reset_at);
        match limits.iter_mut().find(|l| l["label"] == label) {
            Some(existing) => *existing = updated,
            None => limits.push(updated),
        }
    }
    limits.extend(credits(rate_limits));
    json!({"limits": limits})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage() -> Value {
        json!({
            "subscription_type": "pro",
            "rate_limits": {
                "five_hour": {"utilization": 89, "resets_at": "2026-11-26T20:29:59+00:00"},
                "seven_day": {"utilization": 49, "resets_at": "2026-12-01T13:59:59+00:00"},
                "seven_day_opus": null,
                "extra_usage": {"is_enabled": false},
                "limits": [
                    {"kind": "session", "percent": 89, "resets_at": "2026-11-26T20:29:59+00:00", "scope": null},
                    {"kind": "weekly_all", "percent": 49, "resets_at": "2026-12-01T13:59:59+00:00", "scope": null},
                    {"kind": "weekly_scoped", "percent": 3, "resets_at": null, "scope": {"model": {"display_name": "Fable"}}},
                ],
                "spend": {"enabled": true, "percent": 2, "used": {"amount_minor": 233, "currency": "USD", "exponent": 2}},
                "model_scoped": [{"display_name": "Fable", "utilization": 3, "resets_at": null}],
            },
        })
    }

    fn account() -> Account {
        Account::new(Probe {
            claude: "claude".into(),
            cwd: ".".into(),
        })
    }

    #[test]
    fn get_usage_maps_to_makis_limits() {
        assert_eq!(
            usage_view(Some(&usage()), &HashMap::new(), None),
            json!({"limits": [
                {"label": "5-hour", "percentage": 89, "reset_at": "2026-11-26T20:29:59+00:00"},
                {"label": "Weekly", "percentage": 49, "reset_at": "2026-12-01T13:59:59+00:00"},
                {"label": "Weekly (Fable)", "percentage": 3},
                {"label": "Usage credits", "percentage": 2, "detail": "$2.33 spent"},
            ]})
        );
    }

    #[test]
    fn windows_stand_in_for_a_missing_limit_list() {
        let mut usage = usage();
        usage["rate_limits"]
            .as_object_mut()
            .unwrap()
            .remove("limits");
        usage["rate_limits"]["spend"] = Value::Null;
        usage["rate_limits"]["extra_usage"] =
            json!({"is_enabled": true, "utilization": 1.5, "used_credits": 120.0});
        assert_eq!(
            usage_view(Some(&usage), &HashMap::new(), None),
            json!({"limits": [
                {"label": "5-hour", "percentage": 89, "reset_at": "2026-11-26T20:29:59+00:00"},
                {"label": "Weekly", "percentage": 49, "reset_at": "2026-12-01T13:59:59+00:00"},
                {"label": "Weekly (Fable)", "percentage": 3},
                {"label": "Usage credits", "percentage": 2, "detail": "$1.20 spent"},
            ]})
        );
    }

    #[test]
    fn newer_rate_limit_windows_replace_the_matching_limit() {
        let five_hour = json!({"utilization": 0.915, "resetsAt": 1795705800, "status": "allowed"});
        let newer = HashMap::from([("five_hour", &five_hour)]);
        let view = usage_view(Some(&usage()), &newer, None);
        assert_eq!(
            view["limits"][0],
            json!({"label": "5-hour", "percentage": 92, "reset_at": 1795705800000u64})
        );
        assert_eq!(view["limits"][1]["percentage"], 49);
    }

    #[test]
    fn the_per_model_window_takes_the_model_name_from_an_earlier_answer() {
        let scoped = json!({"utilization": 0.41, "resetsAt": 1796000000});
        let newer = HashMap::from([(SCOPED_WINDOW, &scoped)]);
        let view = usage_view(Some(&usage()), &newer, Some("Fable"));
        assert_eq!(
            view["limits"][2],
            json!({"label": "Weekly (Fable)", "percentage": 41, "reset_at": 1796000000000u64})
        );
        assert_eq!(view["limits"].as_array().unwrap().len(), 4);
        let unnamed = usage_view(None, &newer, None);
        assert_eq!(unnamed, json!({"limits": []}));
    }

    #[test]
    fn answers_name_the_scoped_model_only_when_there_is_one() {
        let account = account();
        let scoped_model = || account.state.lock().unwrap().scoped_model.clone();
        account.record_usage(usage());
        assert_eq!(scoped_model().as_deref(), Some("Fable"));
        account.record_usage(json!({"rate_limits": {"five_hour": {"utilization": 5}}}));
        assert_eq!(scoped_model().as_deref(), Some("Fable"));
        account.record_usage(json!({"rate_limits": {"limits": [], "model_scoped": []}}));
        assert_eq!(scoped_model(), None);
        account.record_usage(usage());
        account.record_usage(json!({"rate_limits": {"model_scoped": [
            {"display_name": "Fable", "utilization": 1},
            {"display_name": "Opus", "utilization": 2},
        ]}}));
        assert_eq!(scoped_model(), None);
    }

    #[test]
    fn a_rate_limit_event_alone_is_enough() {
        let account = account();
        assert_eq!(account.usage(), None);
        account.rate_limit(&json!({"unifiedWindows": {
            "five_hour": {"utilization": 0.46, "resetsAt": 1795705800},
            "seven_day": {"utilization": 0.1, "resetsAt": 1796000000},
        }}));
        assert_eq!(
            account.usage(),
            Some(json!({"limits": [
                {"label": "5-hour", "percentage": 46, "reset_at": 1795705800000u64},
                {"label": "Weekly", "percentage": 10, "reset_at": 1796000000000u64},
            ]}))
        );
        account.record_usage(json!({"subscription_type": "pro", "rate_limits": null}));
        assert_eq!(
            account.usage(),
            Some(json!({"plan": "Pro", "limits": [
                {"label": "5-hour", "percentage": 46, "reset_at": 1795705800000u64},
                {"label": "Weekly", "percentage": 10, "reset_at": 1796000000000u64},
            ]}))
        );
        account.record_usage(usage());
        assert_eq!(account.usage().unwrap()["limits"][0]["percentage"], 89);
    }

    #[test]
    fn an_answer_without_limits_says_so_and_counts_as_asked() {
        let account = Account::new(Probe {
            claude: "claude".into(),
            cwd: ".".into(),
        });
        account.record_usage(
            json!({"subscription_type": "pro", "rate_limits_available": true, "rate_limits": null}),
        );
        assert!(account.asked_age().is_some());
        assert_eq!(
            account.usage(),
            Some(json!({"plan": "Pro", "limits": [{"label": "Limits", "detail": UNAVAILABLE}]}))
        );
    }

    #[test]
    fn models_are_listed_once_per_resolved_id() {
        let init = json!({"models": [
            {"value": "default", "resolvedModel": "claude-opus-5-5", "displayName": "Default (recommended)", "supportedEffortLevels": ["low", "max"], "supportsThinkingOff": false},
            {"value": "opus", "resolvedModel": "claude-opus-5-5", "displayName": "Opus 5.5"},
            {"value": "claude-haiku-4-5-20251001", "resolvedModel": "claude-haiku-4-5-20251001", "displayName": "Haiku 4.5", "supportsThinkingOff": true},
        ]});
        let view = models_view(&init);
        let listed: Vec<(&Value, &Value)> = view["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (&m["id"], &m["display_name"]))
            .collect();
        assert_eq!(
            listed,
            [
                (&json!("claude-opus-5-5"), &json!("Opus 5.5")),
                (&json!("claude-haiku-4-5-20251001"), &json!("Haiku 4.5")),
            ]
        );
    }
}

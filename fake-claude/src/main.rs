use std::fs;
use std::io::{BufRead, Write, stdin, stdout};
use std::path::{Path, PathBuf};
use std::process::exit;
use std::time::Duration;

use serde_json::Value;

fn fail(message: String) -> ! {
    eprintln!("fake-claude: {message}");
    exit(1)
}

fn claim_script(path: &Path) -> PathBuf {
    if !path.is_dir() {
        return path.to_owned();
    }
    let mut scripts: Vec<PathBuf> = fs::read_dir(path)
        .unwrap_or_else(|err| fail(format!("read {}: {err}", path.display())))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    scripts.sort();
    for script in scripts {
        let claimed = script.with_extension("used");
        if fs::rename(&script, &claimed).is_ok() {
            return claimed;
        }
    }
    fail(format!("no unclaimed script left in {}", path.display()))
}

fn matches(pattern: &Value, actual: &Value) -> bool {
    match (pattern, actual) {
        (Value::String(p), _) if p == "*" => true,
        (Value::Object(p), Value::Object(a)) => p
            .iter()
            .all(|(k, v)| a.get(k).is_some_and(|av| matches(v, av))),
        (Value::Array(p), Value::Array(a)) => {
            p.len() == a.len() && p.iter().zip(a).all(|(p, a)| matches(p, a))
        }
        _ => pattern == actual,
    }
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
}

/// Saves the session like the CLI: a fork starts with a copy of the resumed session.
fn save_session(args: &[String]) -> Option<PathBuf> {
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")?;
    let id = flag(args, "--session-id")?;
    let dir = Path::new(&config).join("projects").join("fake");
    let inherited = flag(args, "--resume")
        .and_then(|old| fs::read_to_string(dir.join(format!("{old}.jsonl"))).ok())
        .unwrap_or_default();
    let path = dir.join(format!("{id}.jsonl"));
    fs::create_dir_all(&dir)
        .and_then(|_| fs::write(&path, inherited))
        .unwrap_or_else(|err| fail(format!("save session {id}: {err}")));
    Some(path)
}

fn save_entry(session: Option<&PathBuf>, event: &Value) {
    let (Some(path), Some(uuid)) = (session, event["uuid"].as_str()) else {
        return;
    };
    let line = serde_json::json!({"type": event["type"], "uuid": uuid});
    fs::OpenOptions::new()
        .append(true)
        .open(path)
        .and_then(|mut f| writeln!(f, "{line}"))
        .unwrap_or_else(|err| fail(format!("save entry {uuid}: {err}")));
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("2.1.331 (fake-claude)");
        return;
    }
    let script = std::env::var_os("FAKE_CLAUDE_SCRIPT")
        .unwrap_or_else(|| fail("FAKE_CLAUDE_SCRIPT is not set".into()));
    let script = claim_script(Path::new(&script));
    let text = fs::read_to_string(&script)
        .unwrap_or_else(|err| fail(format!("read {}: {err}", script.display())));
    let args: Vec<String> = std::env::args().skip(1).collect();
    let session = save_session(&args);
    let mut input = stdin().lock().lines();
    let mut out = stdout().lock();

    for (n, line) in text
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        let step: Value = serde_json::from_str(line)
            .unwrap_or_else(|err| fail(format!("script line {}: {err}", n + 1)));
        if let Some(event) = step.get("send") {
            save_entry(session.as_ref(), event);
            writeln!(out, "{event}").and_then(|_| out.flush()).ok();
        } else if let Some(pattern) = step.get("recv") {
            let got = match input.next() {
                Some(Ok(got)) => got,
                _ => fail(format!(
                    "script line {}: stdin closed, expected {pattern}",
                    n + 1
                )),
            };
            let actual: Value = serde_json::from_str(&got)
                .unwrap_or_else(|err| fail(format!("stdin is not JSON ({err}): {got}")));
            if !matches(pattern, &actual) {
                fail(format!(
                    "script line {}: expected {pattern}, got {actual}",
                    n + 1
                ));
            }
        } else if let Some(Value::Array(expected)) = step.get("args") {
            let expected: Vec<&str> = expected.iter().filter_map(Value::as_str).collect();
            let fits = |w: &[String]| w.iter().zip(&expected).all(|(a, e)| *e == "*" || a == e);
            if !args.windows(expected.len()).any(fits) {
                fail(format!("args {args:?} lack {expected:?}"));
            }
        } else if let Some(arg) = step.get("no_arg").and_then(Value::as_str) {
            if args.iter().any(|a| a == arg) {
                fail(format!("args {args:?} contain {arg}"));
            }
        } else if let Some(Value::Object(vars)) = step.get("env") {
            for (key, want) in vars {
                let have = std::env::var(key).ok();
                if have.as_deref() != want.as_str() {
                    fail(format!("env {key} is {have:?}, expected {want}"));
                }
            }
        } else if let Some(text) = step.get("stderr").and_then(Value::as_str) {
            eprintln!("{text}");
        } else if let Some(name) = step.get("touch").and_then(Value::as_str) {
            let config = std::env::var_os("CLAUDE_CONFIG_DIR")
                .unwrap_or_else(|| fail("touch needs CLAUDE_CONFIG_DIR".into()));
            fs::write(Path::new(&config).join(name), "")
                .unwrap_or_else(|err| fail(format!("touch {name}: {err}")));
        } else if let Some(ms) = step.get("sleep_ms").and_then(Value::as_u64) {
            std::thread::sleep(Duration::from_millis(ms));
        } else if let Some(code) = step.get("exit").and_then(Value::as_i64) {
            exit(code as i32);
        } else {
            fail(format!("script line {}: unknown step {step}", n + 1));
        }
    }
    for line in input {
        if line.is_err() {
            break;
        }
    }
}

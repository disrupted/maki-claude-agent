use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use std::{env, fs, thread};

use maki_agent::tools::ToolRegistry;
use maki_lua::{PluginHost, Requested};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const VERSION: &str = "1.2.3";
const BINARY: &[u8] = b"#!/bin/sh\necho fake sidecar\n";
const NAME: &str = "maki-claude-agent";

fn repo() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap()
}

fn target() -> &'static str {
    match (env::consts::OS, env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux", "aarch64") => "aarch64-unknown-linux-musl",
        ("linux", "x86_64") => "x86_64-unknown-linux-musl",
        other => panic!("no sidecar target for {other:?}"),
    }
}

fn sha256(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn asset_path() -> String {
    format!("/v{VERSION}/{NAME}-{}", target())
}

struct Server {
    port: u16,
    hits: Arc<AtomicUsize>,
}

impl Server {
    fn start(routes: HashMap<String, (u16, Vec<u8>)>, delay: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let routes = Arc::new(routes);
        let counter = Arc::clone(&hits);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let routes = Arc::clone(&routes);
                let counter = Arc::clone(&counter);
                thread::spawn(move || serve(stream, &routes, &counter, delay));
            }
        });
        Self { port, hits }
    }

    fn serving(body: &[u8]) -> Self {
        Self::start(
            HashMap::from([(asset_path(), (200, body.to_vec()))]),
            Duration::ZERO,
        )
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

fn serve(
    mut stream: TcpStream,
    routes: &HashMap<String, (u16, Vec<u8>)>,
    hits: &AtomicUsize,
    delay: Duration,
) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    reader.read_line(&mut request_line).unwrap();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
            break;
        }
    }
    hits.fetch_add(1, Ordering::SeqCst);
    thread::sleep(delay);
    let path = request_line.split_whitespace().nth(1).unwrap_or_default();
    let (status, body) = routes
        .get(path)
        .cloned()
        .unwrap_or((404, b"Not Found".to_vec()));
    let head = format!(
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
}

fn closed_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Fixture {
    tmp: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        for var in [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
        ] {
            // SAFETY: nextest runs each test in its own process, before any other thread reads the environment.
            unsafe { env::set_var(var, tmp.path()) };
        }
        Self { tmp }
    }

    fn bin_dir(&self) -> PathBuf {
        self.tmp.path().join("bin")
    }

    fn binary(&self) -> PathBuf {
        self.bin_dir().join(VERSION).join(NAME)
    }

    fn allow(&self, port: u16) {
        maki_lua::set_allowed_private_hosts(&[format!("127.0.0.1:{port}")]);
    }

    fn host(&self) -> PluginHost {
        PluginHost::new(Arc::new(ToolRegistry::new())).unwrap()
    }

    fn package(&self, label: &str, entry: &str) -> PathBuf {
        let dir = self.tmp.path().join(format!("pkg-{label}"));
        fs::create_dir_all(dir.join("lua/claude_agent")).unwrap();
        fs::create_dir_all(dir.join("plugin")).unwrap();
        fs::copy(
            repo().join("lua/claude_agent/sidecar.lua"),
            dir.join("lua/claude_agent/sidecar.lua"),
        )
        .unwrap();
        fs::write(dir.join("plugin/test.lua"), entry).unwrap();
        dir
    }

    fn load(&self, host: &PluginHost, label: &str, entry: &str) {
        let manifest: toml::Value =
            toml::from_str(&fs::read_to_string(repo().join("plugin.toml")).unwrap()).unwrap();
        let permissions = Requested::from_manifest(&manifest).granted();
        host.load_package(
            "maki-claude-agent",
            &self.package(label, entry),
            permissions,
            Default::default(),
        )
        .unwrap();
    }

    fn ensure_with(&self, host: &PluginHost, label: &str, release: Value, base_url: &str) -> Value {
        let input = self.tmp.path().join(format!("input-{label}.json"));
        let output = self.tmp.path().join(format!("output-{label}.json"));
        let args = json!({
            "release": release,
            "opts": { "dir": self.bin_dir(), "base_url": base_url },
            "out": output,
        });
        fs::write(&input, args.to_string()).unwrap();
        let entry = format!(
            r#"local sidecar = require("claude_agent.sidecar")
local args = maki.json.decode(assert(maki.fs.read([==[{}]==])))
local path, err = sidecar.ensure(args.release, args.opts)
assert(maki.fs.write(args.out, maki.json.encode({{ path = path, err = err }})))
"#,
            input.display()
        );
        self.load(host, label, &entry);
        serde_json::from_str(&fs::read_to_string(output).unwrap()).unwrap()
    }

    fn ensure(&self, release: Value, base_url: &str) -> Value {
        self.ensure_with(&self.host(), "main", release, base_url)
    }

    fn leftovers(&self) -> Vec<String> {
        fs::read_dir(self.bin_dir().join(VERSION))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|name| name != NAME)
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn release_for(binary: &[u8]) -> Value {
    json!({ "version": VERSION, "sha256": { target(): sha256(binary) } })
}

fn error(result: &Value) -> &str {
    assert!(result.get("path").is_none(), "{result}");
    result["err"].as_str().expect("an error")
}

#[test]
fn downloads_verifies_and_installs_the_binary() {
    let fixture = Fixture::new();
    let server = Server::serving(BINARY);
    fixture.allow(server.port);
    let old = fixture.bin_dir().join("1.0.0");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join(NAME), b"old").unwrap();

    let result = fixture.ensure(release_for(BINARY), &server.base_url());

    assert_eq!(result["path"], json!(fixture.binary()), "{result}");
    assert_eq!(fs::read(fixture.binary()).unwrap(), BINARY);
    let mode = fs::metadata(fixture.binary()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
    assert!(!old.exists(), "the old version dir is still there");
    assert_eq!(fixture.leftovers(), Vec::<String>::new());
    assert_eq!(server.hits(), 1);
}

#[test]
fn uses_a_cached_binary_without_a_request() {
    let fixture = Fixture::new();
    let server = Server::serving(BINARY);
    fixture.allow(server.port);
    fs::create_dir_all(fixture.binary().parent().unwrap()).unwrap();
    fs::write(fixture.binary(), BINARY).unwrap();

    let result = fixture.ensure(release_for(BINARY), &server.base_url());

    assert_eq!(result["path"], json!(fixture.binary()), "{result}");
    assert_eq!(server.hits(), 0);
}

#[test]
fn downloads_a_damaged_cached_binary_again() {
    let fixture = Fixture::new();
    let server = Server::serving(BINARY);
    fixture.allow(server.port);
    fs::create_dir_all(fixture.binary().parent().unwrap()).unwrap();
    fs::write(fixture.binary(), b"damaged").unwrap();

    let result = fixture.ensure(release_for(BINARY), &server.base_url());

    assert_eq!(result["path"], json!(fixture.binary()), "{result}");
    assert_eq!(fs::read(fixture.binary()).unwrap(), BINARY);
    assert_eq!(server.hits(), 1);
}

#[test]
fn refuses_a_download_with_another_hash() {
    let fixture = Fixture::new();
    let server = Server::serving(b"tampered");
    fixture.allow(server.port);

    let result = fixture.ensure(release_for(BINARY), &server.base_url());

    let err = error(&result);
    assert!(err.contains(&asset_path()), "{err}");
    assert!(err.contains(&sha256(b"tampered")), "{err}");
    assert!(err.contains(&sha256(BINARY)), "{err}");
    assert!(!fixture.binary().exists());
    assert_eq!(fixture.leftovers(), Vec::<String>::new());
}

#[test]
fn reports_a_missing_release_file() {
    let fixture = Fixture::new();
    let server = Server::start(HashMap::new(), Duration::ZERO);
    fixture.allow(server.port);

    let result = fixture.ensure(release_for(BINARY), &server.base_url());

    let err = error(&result);
    assert!(
        err.contains(&format!("{}{}", server.base_url(), asset_path())),
        "{err}"
    );
    assert!(err.contains("HTTP 404"), "{err}");
    assert!(!fixture.binary().exists());
}

#[test]
fn reports_an_unreachable_server() {
    let fixture = Fixture::new();
    let port = closed_port();
    fixture.allow(port);

    let result = fixture.ensure(release_for(BINARY), &format!("http://127.0.0.1:{port}"));

    let err = error(&result);
    assert!(
        err.contains(&format!("127.0.0.1:{port}{}", asset_path())),
        "{err}"
    );
    assert!(err.contains("failed"), "{err}");
}

#[test]
fn refuses_a_target_the_release_has_no_binary_for() {
    let fixture = Fixture::new();
    let server = Server::serving(BINARY);
    fixture.allow(server.port);
    let release =
        json!({ "version": VERSION, "sha256": { "riscv64gc-unknown-linux-musl": sha256(BINARY) } });

    let result = fixture.ensure(release, &server.base_url());

    let err = error(&result);
    assert!(err.contains(target()), "{err}");
    assert!(err.contains("isn't supported"), "{err}");
    assert_eq!(server.hits(), 0);
}

#[test]
fn maps_uname_to_release_targets() {
    let fixture = Fixture::new();
    fixture.load(
        &fixture.host(),
        "targets",
        r#"local sidecar = require("claude_agent.sidecar")
local cases = {
  ["Darwin arm64"] = "aarch64-apple-darwin",
  ["Darwin x86_64"] = "x86_64-apple-darwin",
  ["Linux aarch64"] = "aarch64-unknown-linux-musl",
  ["Linux arm64"] = "aarch64-unknown-linux-musl",
  ["Linux x86_64"] = "x86_64-unknown-linux-musl",
}
for system, expected in pairs(cases) do
  assert(sidecar.target_for(system) == expected, system)
end
assert(sidecar.target_for("FreeBSD amd64") == nil)
assert(sidecar.target_for("Linux armv7l") == nil)
"#,
    );
}

#[test]
fn names_the_missing_hash_tool() {
    let fixture = Fixture::new();
    let server = Server::serving(BINARY);
    fixture.allow(server.port);
    let tools = fixture.tmp.path().join("tools");
    fs::create_dir_all(&tools).unwrap();
    for tool in ["uname", "chmod"] {
        let found = env::split_paths(&env::var_os("PATH").unwrap())
            .map(|dir| dir.join(tool))
            .find(|path| path.is_file())
            .unwrap();
        std::os::unix::fs::symlink(found, tools.join(tool)).unwrap();
    }
    // SAFETY: as in Fixture::new.
    unsafe { env::set_var("PATH", &tools) };

    let result = fixture.ensure(release_for(BINARY), &server.base_url());

    let err = error(&result);
    assert!(err.contains("shasum or sha256sum"), "{err}");
    assert!(!fixture.binary().exists());
    assert_eq!(fixture.leftovers(), Vec::<String>::new());
}

#[test]
fn two_processes_downloading_at_once_both_get_the_binary() {
    let fixture = Arc::new(Fixture::new());
    let server = Server::start(
        HashMap::from([(asset_path(), (200, BINARY.to_vec()))]),
        Duration::from_millis(500),
    );
    fixture.allow(server.port);
    let base_url = server.base_url();

    let runs: Vec<_> = ["a", "b"]
        .into_iter()
        .map(|label| {
            let fixture = Arc::clone(&fixture);
            let base_url = base_url.clone();
            thread::spawn(move || {
                fixture.ensure_with(&fixture.host(), label, release_for(BINARY), &base_url)
            })
        })
        .collect();
    let results: Vec<Value> = runs.into_iter().map(|run| run.join().unwrap()).collect();

    for result in &results {
        assert_eq!(result["path"], json!(fixture.binary()), "{result}");
    }
    assert_eq!(server.hits(), 2, "both downloads overlapped");
    assert_eq!(fs::read(fixture.binary()).unwrap(), BINARY);
    assert_eq!(fixture.leftovers(), Vec::<String>::new());
}

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::history::Fingerprint;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexEntry {
    pub pos: usize,
    pub prefix: String,
    pub message: String,
    pub uuid: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct Header {
    cwd: String,
    model: String,
    pid: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Branch {
    pub session: String,
    pub at: IndexEntry,
    pub inherited: Vec<IndexEntry>,
}

struct Record {
    session: String,
    header: Header,
    entries: Vec<IndexEntry>,
    modified: SystemTime,
}

pub struct ClaudeDirs {
    pub config: PathBuf,
    pub tmp: PathBuf,
}

impl ClaudeDirs {
    pub fn from_env() -> Self {
        let config = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".claude"));
        let tmp = std::env::var_os("CLAUDE_CODE_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        Self { config, tmp }
    }

    fn session_file(&self, session: &str) -> Option<PathBuf> {
        subdirs(&self.config.join("projects"))
            .map(|dir| dir.join(format!("{session}.jsonl")))
            .find(|path| path.is_file())
    }

    fn remove_session(&self, session: &str) {
        for project in subdirs(&self.config.join("projects")) {
            remove(&project.join(format!("{session}.jsonl")));
            remove(&project.join(session));
        }
        let owners = fs::read_dir(&self.tmp).into_iter().flatten().flatten();
        for owner in owners.filter(|e| e.file_name().to_string_lossy().starts_with("claude-")) {
            for project in subdirs(&owner.path()) {
                remove(&project.join(session));
            }
        }
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

pub fn default_state_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(".local/state"))
        .join("maki-claude-agent")
}

fn subdirs(dir: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
}

fn remove(path: &Path) {
    let result = if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    match result {
        Ok(()) => debug!("removed {}", path.display()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => warn!("could not remove {}: {err}", path.display()),
    }
}

pub fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    let sent = unsafe { libc::kill(pid, 0) } == 0;
    sent || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The fork index. Every file is a cache, so losing the directory only costs an import.
pub struct Store {
    dir: PathBuf,
    cwd: String,
    pid: u32,
    claude: ClaudeDirs,
}

impl Store {
    pub fn new(state_dir: &Path, cwd: &Path, claude: ClaudeDirs) -> io::Result<Self> {
        let dir = state_dir.join("sessions");
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            cwd: cwd.to_string_lossy().into_owned(),
            pid: std::process::id(),
            claude,
        })
    }

    fn path(&self, session: &str) -> PathBuf {
        self.dir.join(format!("{session}.jsonl"))
    }

    pub fn create(&self, session: &str, model: &str, entries: &[IndexEntry]) -> io::Result<()> {
        let header = Header {
            cwd: self.cwd.clone(),
            model: model.to_owned(),
            pid: self.pid,
        };
        let mut text = serde_json::to_string(&header)?;
        text.push('\n');
        for entry in entries {
            text.push_str(&serde_json::to_string(entry)?);
            text.push('\n');
        }
        fs::write(self.path(session), text)
    }

    pub fn append(&self, session: &str, entries: &[IndexEntry]) -> io::Result<()> {
        let mut text = String::new();
        for entry in entries {
            text.push_str(&serde_json::to_string(entry)?);
            text.push('\n');
        }
        OpenOptions::new()
            .append(true)
            .open(self.path(session))?
            .write_all(text.as_bytes())
    }

    fn records(&self) -> Vec<Record> {
        let files = fs::read_dir(&self.dir).into_iter().flatten().flatten();
        files.filter_map(|e| read_record(&e.path())).collect()
    }

    /// Saved sessions sharing a stretch of `fingerprints` up to an assistant message, longest first.
    pub fn find(&self, model: &str, fingerprints: &[Fingerprint]) -> Vec<Branch> {
        let Some(last) = fingerprints.len().checked_sub(1) else {
            return Vec::new();
        };
        let mut records: Vec<Record> = self
            .records()
            .into_iter()
            .filter(|r| r.header.cwd == self.cwd && r.header.model == model)
            .collect();
        records.sort_by_key(|r| std::cmp::Reverse(r.modified));
        let mut branches: Vec<Branch> = records
            .into_iter()
            .filter_map(|record| {
                let at = record
                    .entries
                    .iter()
                    .filter(|e| e.pos < last && fingerprints[e.pos].prefix == e.prefix)
                    .max_by_key(|e| e.pos)?
                    .clone();
                let inherited = record
                    .entries
                    .into_iter()
                    .filter(|e| e.pos <= at.pos)
                    .collect();
                Some(Branch {
                    session: record.session,
                    at,
                    inherited,
                })
            })
            .collect();
        branches.sort_by_key(|b| std::cmp::Reverse(b.at.pos));
        branches
    }

    /// Whether the CLI has written the entry `uuid` to the saved session yet.
    pub fn saved(&self, session: &str, uuid: &str) -> bool {
        let needle = format!(r#""uuid":"{uuid}""#);
        self.claude
            .session_file(session)
            .and_then(|path| fs::read_to_string(path).ok())
            .is_some_and(|text| text.contains(&needle))
    }

    /// Message fingerprints of assistant messages that a process with `model` wrote.
    pub fn known_messages(&self, model: &str) -> HashSet<String> {
        self.records()
            .into_iter()
            .filter(|r| r.header.model == model)
            .flat_map(|r| r.entries.into_iter().map(|e| e.message))
            .collect()
    }

    /// Deletes sessions older than `max_age` that no live process needs, with the CLI's files.
    pub fn sweep(&self, live: &HashSet<String>, max_age: Duration) {
        let now = SystemTime::now();
        for record in self.records() {
            let ours = record.header.pid == self.pid;
            let age = now.duration_since(record.modified).unwrap_or_default();
            if live.contains(&record.session)
                || (!ours && alive(record.header.pid))
                || age < max_age
            {
                continue;
            }
            info!(session = record.session, "removing saved claude session");
            self.claude.remove_session(&record.session);
            remove(&self.path(&record.session));
        }
    }
}

fn read_record(path: &Path) -> Option<Record> {
    if path.extension().is_none_or(|x| x != "jsonl") {
        return None;
    }
    let session = path.file_stem()?.to_string_lossy().into_owned();
    let file = File::open(path).ok()?;
    let modified = file.metadata().and_then(|m| m.modified()).ok()?;
    let mut lines = BufReader::new(file).lines().map_while(Result::ok);
    let header: Header = serde_json::from_str(&lines.next()?).ok()?;
    let entries = lines
        .filter_map(|l| serde_json::from_str(&l).ok())
        .collect();
    Some(Record {
        session,
        header,
        entries,
        modified,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::fingerprints;
    use serde_json::json;

    struct Dirs {
        _root: tempfile::TempDir,
        state: PathBuf,
        config: PathBuf,
        tmp: PathBuf,
    }

    fn dirs() -> Dirs {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().to_owned();
        Dirs {
            _root: root,
            state: path.join("state"),
            config: path.join("config"),
            tmp: path.join("tmp"),
        }
    }

    fn store(d: &Dirs, cwd: &str) -> Store {
        let claude = ClaudeDirs {
            config: d.config.clone(),
            tmp: d.tmp.clone(),
        };
        Store::new(&d.state, Path::new(cwd), claude).unwrap()
    }

    fn saved(d: &Dirs, session: &str) -> PathBuf {
        let path = d
            .config
            .join("projects/-fake-cwd")
            .join(format!("{session}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{}\n").unwrap();
        path
    }

    fn history(n: usize) -> Vec<serde_json::Value> {
        (0..n)
            .map(|i| {
                let role = if i % 2 == 0 { "user" } else { "assistant" };
                json!({"role": role, "content": [{"type": "text", "text": format!("m{i}")}]})
            })
            .collect()
    }

    fn entry(fps: &[Fingerprint], pos: usize) -> IndexEntry {
        IndexEntry {
            pos,
            prefix: fps[pos].prefix.clone(),
            message: fps[pos].message.clone(),
            uuid: format!("u{pos}"),
        }
    }

    #[test]
    fn finds_the_longest_branches_with_their_inherited_entries() {
        let d = dirs();
        let s = store(&d, "/fake/cwd");
        let fps = fingerprints(&history(7));
        s.create("a", "m", &[entry(&fps, 1)]).unwrap();
        s.create("b", "m", &[entry(&fps, 1)]).unwrap();
        s.append("b", &[entry(&fps, 3), entry(&fps, 5)]).unwrap();

        let branches = s.find("m", &fingerprints(&history(5)));
        let found: Vec<(&str, usize)> = branches
            .iter()
            .map(|b| (b.session.as_str(), b.at.pos))
            .collect();
        assert_eq!(found, [("b", 3), ("a", 1)]);
        assert_eq!(branches[0].inherited, vec![entry(&fps, 1), entry(&fps, 3)]);

        let mut edited = history(5);
        edited[2] = json!({"role": "user", "content": [{"type": "text", "text": "edited"}]});
        assert!(
            s.find("m", &fingerprints(&edited))
                .iter()
                .all(|b| b.at.pos == 1)
        );
        assert!(s.find("other", &fingerprints(&history(5))).is_empty());
        assert!(
            store(&d, "/elsewhere")
                .find("m", &fingerprints(&history(5)))
                .is_empty()
        );
    }

    #[test]
    fn saved_looks_for_the_uuid_in_the_session_file() {
        let d = dirs();
        let s = store(&d, "/fake/cwd");
        let path = saved(&d, "a");
        assert!(!s.saved("a", "u1"));
        fs::write(&path, "{\"type\":\"assistant\",\"uuid\":\"u1\"}\n").unwrap();
        assert!(s.saved("a", "u1"));
        assert!(!s.saved("a", "u"));
        assert!(!s.saved("b", "u1"));
    }

    #[test]
    fn known_messages_are_per_model() {
        let d = dirs();
        let s = store(&d, "/fake/cwd");
        let fps = fingerprints(&history(3));
        s.create("a", "m", &[entry(&fps, 1)]).unwrap();
        assert!(s.known_messages("m").contains(&fps[1].message));
        assert!(s.known_messages("n").is_empty());
    }

    #[test]
    fn sweep_removes_old_sessions_and_their_files() {
        let d = dirs();
        let s = store(&d, "/fake/cwd");
        let file = saved(&d, "old");
        fs::create_dir_all(d.config.join("projects/-fake-cwd/old/tool-results")).unwrap();
        let images = d.tmp.join("claude-501/-fake-cwd/old/images");
        fs::create_dir_all(&images).unwrap();
        saved(&d, "live");
        s.create("old", "m", &[]).unwrap();
        s.create("live", "m", &[]).unwrap();

        s.sweep(&HashSet::new(), Duration::from_secs(3600));
        assert!(file.exists());

        s.sweep(&HashSet::from(["live".to_owned()]), Duration::ZERO);
        assert!(!file.exists());
        assert!(!d.config.join("projects/-fake-cwd/old").exists());
        assert!(!d.tmp.join("claude-501/-fake-cwd/old").exists());
        assert!(d.tmp.join("claude-501/-fake-cwd").exists());
        assert!(!s.path("old").exists());
        assert!(s.path("live").exists());
    }

    #[test]
    fn sweep_leaves_records_of_running_sidecars() {
        let d = dirs();
        let s = store(&d, "/fake/cwd");
        s.create("other", "m", &[]).unwrap();
        let text = fs::read_to_string(s.path("other")).unwrap();
        let header = format!(r#""pid":{}"#, std::process::id());
        let parent = format!(r#""pid":{}"#, std::os::unix::process::parent_id());
        fs::write(s.path("other"), text.replace(&header, &parent)).unwrap();
        s.sweep(&HashSet::new(), Duration::ZERO);
        assert!(s.path("other").exists());
    }
}

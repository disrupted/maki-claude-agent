use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use tracing::debug;

use crate::index::alive;

/// The sidecar's scratch dir, named after its pid. A killed sidecar can't remove its own, so startup removes those of dead pids.
pub struct RunDir {
    path: PathBuf,
}

impl RunDir {
    pub fn create() -> io::Result<Self> {
        Self::create_in(&std::env::temp_dir().join("maki-claude-agent"))
    }

    fn create_in(root: &Path) -> io::Result<Self> {
        DirBuilder::new().recursive(true).mode(0o700).create(root)?;
        sweep(root);
        let path = root.join(std::process::id().to_string());
        let _ = fs::remove_dir_all(&path);
        DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn sweep(root: &Path) {
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let dead = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
            .is_some_and(|pid| !alive(pid));
        if dead && fs::remove_dir_all(entry.path()).is_ok() {
            debug!("removed {}", entry.path().display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirs_of_dead_sidecars_are_removed() {
        let root = tempfile::tempdir().unwrap();
        let stale = root.path().join(u32::MAX.to_string());
        fs::create_dir(&stale).unwrap();
        fs::write(stale.join("system-1.txt"), "x").unwrap();
        let other = root.path().join("not-a-pid");
        fs::create_dir(&other).unwrap();

        let dir = RunDir::create_in(root.path()).unwrap();
        assert!(!stale.exists());
        assert!(other.exists());
        assert!(dir.path().is_dir());
        let path = dir.path().to_owned();
        drop(dir);
        assert!(!path.exists());
    }
}

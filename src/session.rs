//! Persistence of open tabs, including unsaved content, across launches.
//!
//! [`SessionStore`] is installed as a global by the application. It keeps one
//! entry per editor window and rewrites `session.json` in the config directory
//! whenever an entry changes. Only one process may own the session at a time:
//! later instances run without it and keep the regular unsaved-changes prompts.

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use gpui::Global;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::VelotypeConfigDirs;

/// One persisted editor tab.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct TabSession {
    /// Backing file, absent for untitled documents.
    pub(crate) path: Option<PathBuf>,
    /// Document text. Absent for clean files, which are re-read from disk.
    pub(crate) content: Option<String>,
    /// Whether `content` has changes that were never written to `path`.
    pub(crate) dirty: bool,
    /// Whether the tab was showing the Markdown source view.
    pub(crate) source_mode: bool,
    /// Asset folder chosen for images pasted into an untitled document.
    pub(crate) image_assets_dir: Option<PathBuf>,
}

/// The tabs of one editor window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct WindowSession {
    /// Tabs in display order.
    pub(crate) tabs: Vec<TabSession>,
    /// Index of the selected tab.
    pub(crate) active: usize,
}

/// On-disk layout of `session.json`.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct SessionFile {
    windows: Vec<WindowSession>,
}

/// Process-wide owner of the session file.
pub(crate) struct SessionStore {
    /// Location of `session.json`.
    path: PathBuf,
    /// Current windows, keyed by the identity of their editor.
    windows: Vec<(Uuid, WindowSession)>,
    /// Keeps other Velotype processes from overwriting this session.
    _lock: File,
}

impl Global for SessionStore {}

impl SessionStore {
    /// Opens the session in the system config directory.
    pub(crate) fn open_default() -> anyhow::Result<Self> {
        Self::open(&VelotypeConfigDirs::from_system()?.session_file())
    }

    /// Locks and loads the session stored at `path`.
    ///
    /// An unparsable file is renamed to `*.json.bak` so that it is not lost.
    pub(crate) fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create '{}'", parent.display()))?;
        }
        let lock_path = path.with_extension("lock");
        let lock = File::create(&lock_path)
            .with_context(|| format!("failed to create '{}'", lock_path.display()))?;
        lock.try_lock()
            .context("the session is in use by another Velotype process")?;

        let file = match fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<SessionFile>(&bytes) {
                Ok(file) => file,
                Err(err) => {
                    let backup = path.with_extension("json.bak");
                    fs::rename(path, &backup)
                        .with_context(|| format!("failed to back up unreadable session: {err}"))?;
                    eprintln!("unreadable session moved to '{}': {err}", backup.display());
                    SessionFile::default()
                }
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => SessionFile::default(),
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read '{}'", path.display()));
            }
        };

        Ok(Self {
            path: path.to_path_buf(),
            windows: file
                .windows
                .into_iter()
                .filter(|window| !window.tabs.is_empty())
                .map(|window| (Uuid::new_v4(), window))
                .collect(),
            _lock: lock,
        })
    }

    /// Returns the loaded windows together with their keys.
    pub(crate) fn windows(&self) -> Vec<(Uuid, WindowSession)> {
        self.windows.clone()
    }

    /// Stores one window and writes the file if anything changed.
    pub(crate) fn update_window(&mut self, key: Uuid, session: WindowSession) -> io::Result<()> {
        match self.windows.iter_mut().find(|(other, _)| *other == key) {
            Some((_, current)) if *current == session => return Ok(()),
            Some((_, current)) => *current = session,
            None => self.windows.push((key, session)),
        }
        let result = self.write();
        if result.is_err() {
            // Forget the entry so that the next update retries the write.
            self.windows.retain(|(other, _)| *other != key);
        }
        result
    }

    /// Drops a window the user closed.
    pub(crate) fn remove_window(&mut self, key: Uuid) -> io::Result<()> {
        self.windows.retain(|(other, _)| *other != key);
        self.write()
    }

    /// Atomically replaces the session file.
    fn write(&self) -> io::Result<()> {
        let file = SessionFile {
            windows: self
                .windows
                .iter()
                .map(|(_, window)| window.clone())
                .collect(),
        };
        let bytes = serde_json::to_vec(&file)?;
        let temporary = self.path.with_extension("json.tmp");
        let mut handle = File::create(&temporary)?;
        handle.write_all(&bytes)?;
        handle.sync_all()?;
        drop(handle);
        fs::rename(&temporary, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_session_path() -> PathBuf {
        std::env::temp_dir()
            .join(format!("velotype-session-{}", Uuid::new_v4()))
            .join("session.json")
    }

    fn unsaved_window(text: &str) -> WindowSession {
        WindowSession {
            tabs: vec![TabSession {
                content: Some(text.into()),
                dirty: true,
                ..TabSession::default()
            }],
            active: 0,
        }
    }

    #[test]
    fn unsaved_tabs_survive_reopening_the_store() {
        let path = temp_session_path();
        let mut store = SessionStore::open(&path).unwrap();
        store
            .update_window(Uuid::new_v4(), unsaved_window("draft"))
            .unwrap();
        drop(store);

        let store = SessionStore::open(&path).unwrap();
        assert_eq!(store.windows()[0].1, unsaved_window("draft"));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_second_owner_is_rejected() {
        let path = temp_session_path();
        let _store = SessionStore::open(&path).unwrap();
        assert!(SessionStore::open(&path).is_err());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn unreadable_session_is_backed_up() {
        let path = temp_session_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"not json").unwrap();

        let store = SessionStore::open(&path).unwrap();

        assert!(store.windows().is_empty());
        assert_eq!(
            fs::read(path.with_extension("json.bak")).unwrap(),
            b"not json"
        );
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}

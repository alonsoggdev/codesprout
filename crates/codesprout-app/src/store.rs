//! Persisted state: settings, repository list, open tabs and accounts.

use std::collections::HashMap;
use std::fs::{self, File, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use codesprout_core::credentials::Account;
use codesprout_core::repo::CommitOrder;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ThemePref {
    #[default]
    Dark,
    Light,
    System,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ActionScope {
    #[default]
    Commit,
    File,
    Repo,
}

impl ActionScope {
    pub fn label(self) -> &'static str {
        match self {
            ActionScope::Commit => "Commit",
            ActionScope::File => "Archivo",
            ActionScope::Repo => "Repositorio",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CustomAction {
    pub name: String,
    pub program: String,
    pub args: String,
    pub scope: ActionScope,
    /// Show the output in a dialog when it finishes.
    pub show_output: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: ThemePref,
    pub max_commits: usize,
    pub auto_fetch_min: u32,
    pub all_branches: bool,
    /// Order of the commits in the history: by date or by parent.
    pub commit_order: CommitOrder,
    pub pull_rebase: bool,
    /// Last choice in the fetch dialog: delete local branches whose remote branch is gone.
    pub fetch_delete_gone: bool,
    pub clone_dir: String,
    /// Spacing between the lanes of the history graph.
    pub zoom: f32,
    pub ignore_whitespace: bool,
    pub context_lines: u32,
    pub word_diff: bool,
    pub sidebar_width: f32,
    pub detail_height: f32,
    /// Width of the commit's message and files, next to the diff. None: in proportion to the
    /// window, until the user drags the splitter.
    pub detail_width: Option<f32>,
    pub changes_width: f32,
    pub collapsed: HashMap<String, bool>,
    pub custom_actions: Vec<CustomAction>,
    pub sign_commits: bool,
    pub window: Option<[f32; 4]>,
    pub maximized: bool,
    pub check_updates: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemePref::Dark,
            max_commits: 5000,
            auto_fetch_min: 0,
            all_branches: true,
            commit_order: CommitOrder::Date,
            pull_rebase: false,
            fetch_delete_gone: false,
            clone_dir: String::new(),
            zoom: 1.0,
            ignore_whitespace: false,
            context_lines: 3,
            word_diff: true,
            sidebar_width: 250.0,
            detail_height: 330.0,
            detail_width: None,
            changes_width: 380.0,
            collapsed: HashMap::new(),
            custom_actions: vec![],
            sign_commits: false,
            window: None,
            maximized: false,
            check_updates: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoEntry {
    pub path: String,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Store {
    pub settings: Settings,
    pub repos: Vec<RepoEntry>,
    pub tabs: Vec<String>,
    pub active: Option<String>,
    /// Repositories shown at the same time (two or more) when the screen is split.
    pub split: Vec<String>,
    /// Panes stacked top to bottom instead of side by side.
    pub split_vertical: bool,
    pub accounts: Vec<Account>,
    /// Commit messages half written, by repository.
    pub drafts: HashMap<String, String>,
    /// Something about the settings the user has to know when the app opens.
    #[serde(skip)]
    pub notice: Option<String>,
    /// The file could not be read, so it must not be overwritten.
    #[serde(skip)]
    read_only: bool,
    /// Held by the window that saves the settings, for as long as it is open.
    #[serde(skip)]
    lock: Option<Arc<File>>,
    /// Another window had the lock: this one read the file before that window's last changes.
    #[serde(skip)]
    waited: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Saved {
    Done,
    Failed,
    /// Another window of the app is the one saving.
    OtherWindow,
}

enum ReadError {
    Damaged,
    Unreadable(std::io::Error),
}

/// None if there is no file.
fn read(f: &Path) -> Result<Option<Store>, ReadError> {
    let bytes = match fs::read(f) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ReadError::Unreadable(e)),
    };
    let text = String::from_utf8(bytes).map_err(|_| ReadError::Damaged)?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).map(Some).map_err(|_| ReadError::Damaged)
}

fn file() -> Option<PathBuf> {
    let base = dirs::config_dir()?;
    let dir = base.join("CodeSprout");
    // the app used to be called Destiny Stone: keep its settings and repositories
    let legacy = base.join("DestinyStone");
    if !dir.exists() && legacy.is_dir() {
        let _ = std::fs::rename(&legacy, &dir);
    }
    Some(dir.join("state.json"))
}

impl Store {
    pub fn load() -> Store {
        file().map(|f| Store::load_from(&f)).unwrap_or_default()
    }

    /// Reads the settings. If they are damaged they are set aside, never overwritten, and the ones
    /// from the last time the app opened are used.
    fn load_from(f: &Path) -> Store {
        let backup = f.with_extension("json.bak");
        let mut s = match read(f) {
            Ok(Some(s)) => {
                let _ = fs::copy(f, &backup);
                s
            }
            Ok(None) => Store::default(),
            Err(ReadError::Damaged) => {
                let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                let aside = f.with_extension(format!("damaged-{secs}.json"));
                let kept = fs::rename(f, &aside).is_ok();
                let previous = read(&backup).ok().flatten();
                let used = if previous.is_some() { "Se han recuperado los de la última vez que se abrió la app." } else { "Se han puesto los valores iniciales." };
                let place = if kept { format!("El archivo dañado está en {}.", aside.display()) } else { format!("No se guardará ningún cambio, para no sobrescribir {}.", f.display()) };
                Store { notice: Some(format!("No se han podido leer los ajustes porque el archivo está dañado o es de una versión más nueva. {used}\n\n{place}")), read_only: !kept, ..previous.unwrap_or_default() }
            }
            Err(ReadError::Unreadable(e)) => Store {
                notice: Some(format!("No se han podido leer los ajustes: {e}.\n\nLo que cambies ahora no se guardará, para no sobrescribir {}.", f.display())),
                read_only: true,
                ..Default::default()
            },
        };
        s.take_lock(f);
        s.drafts.retain(|k, m| !m.trim().is_empty() && s.repos.iter().any(|r| &r.path == k));
        s.tabs.retain(|t| s.repos.iter().any(|r| &r.path == t));
        if s.active.as_ref().is_some_and(|a| !s.tabs.contains(a)) {
            s.active = s.tabs.first().cloned();
        }
        s.split.retain(|k| s.tabs.contains(k));
        s.split.dedup();
        if s.split.len() < 2 || s.active.as_ref().is_none_or(|a| !s.split.contains(a)) {
            s.split.clear();
        }
        s.settings.zoom = s.settings.zoom.clamp(0.4, 2.5);
        s
    }

    pub fn save(&mut self) -> Saved {
        file().map_or(Saved::Failed, |f| self.save_to(&f))
    }

    fn save_to(&mut self, f: &Path) -> Saved {
        if self.read_only {
            return Saved::Failed;
        }
        if !self.take_lock(f) {
            return Saved::OtherWindow;
        }
        if std::mem::take(&mut self.waited) {
            if let Ok(Some(other)) = read(f) {
                self.absorb(other);
            }
        }
        let tmp = f.with_extension(format!("json.{}.tmp", std::process::id()));
        let write = || -> std::io::Result<()> {
            let text = serde_json::to_string_pretty(self)?;
            let mut file = File::create(&tmp)?;
            file.write_all(text.as_bytes())?;
            // on disk before it replaces the good one, or a power cut could leave it empty
            file.sync_all()?;
            fs::rename(&tmp, f)
        };
        match write() {
            Ok(()) => Saved::Done,
            Err(_) => {
                let _ = fs::remove_file(&tmp);
                Saved::Failed
            }
        }
    }

    /// Whether this window is the one that saves. Where files cannot be locked, all of them are.
    fn take_lock(&mut self, f: &Path) -> bool {
        if self.lock.is_some() {
            return true;
        }
        if let Some(dir) = f.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let Ok(file) = File::options().create(true).truncate(false).write(true).open(f.with_extension("lock")) else { return true };
        match file.try_lock() {
            Ok(()) => self.lock = Some(Arc::new(file)),
            Err(TryLockError::WouldBlock) => {
                self.waited = true;
                return false;
            }
            Err(TryLockError::Error(_)) => {}
        }
        true
    }

    /// Adds what another window saved and this one does not have. The open tabs of this one know
    /// better whether they have a message half written.
    fn absorb(&mut self, other: Store) {
        for r in other.repos {
            if !self.repos.iter().any(|x| x.path == r.path) {
                self.repos.push(r);
            }
        }
        // the last account is the one in use: this window's
        let new: Vec<Account> = other.accounts.into_iter().filter(|a| !self.accounts.contains(a)).collect();
        self.accounts.splice(0..0, new);
        for a in other.settings.custom_actions {
            if !self.settings.custom_actions.iter().any(|x| x.name == a.name) {
                self.settings.custom_actions.push(a);
            }
        }
        for (k, m) in other.drafts {
            if !self.tabs.contains(&k) {
                self.drafts.entry(k).or_insert(m);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(repo: &str) -> Store {
        Store { repos: vec![RepoEntry { path: repo.into(), name: repo.into() }], tabs: vec![repo.into()], ..Default::default() }
    }

    #[test]
    fn keeps_repositories_and_drafts() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("state.json");
        let mut s = sample("uno");
        s.drafts.insert("uno".into(), "A medias\n\nCon cuerpo".into());
        s.drafts.insert("quitado".into(), "de un repositorio que ya no está".into());
        assert_eq!(s.save_to(&f), Saved::Done);
        drop(s);
        let s = Store::load_from(&f);
        assert_eq!(s.repos.len(), 1);
        assert_eq!(s.drafts.get("uno").map(String::as_str), Some("A medias\n\nCon cuerpo"));
        assert_eq!(s.drafts.len(), 1);
        assert!(s.notice.is_none());
    }

    #[test]
    fn a_damaged_file_is_set_aside_and_the_previous_one_used() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("state.json");
        assert_eq!(sample("uno").save_to(&f), Saved::Done);
        // opening the app is what leaves the copy
        drop(Store::load_from(&f));
        fs::write(&f, "{ \"repos\": [").unwrap();
        let mut s = Store::load_from(&f);
        assert_eq!(s.repos[0].path, "uno");
        assert!(s.notice.take().unwrap().contains("dañado"));
        let aside = fs::read_dir(tmp.path()).unwrap().flatten().find(|e| e.file_name().to_string_lossy().contains("damaged")).unwrap();
        assert_eq!(fs::read_to_string(aside.path()).unwrap(), "{ \"repos\": [");
        assert_eq!(s.save_to(&f), Saved::Done);
        drop(s);
        assert!(Store::load_from(&f).notice.is_none());
    }

    #[test]
    fn a_file_that_cannot_be_read_is_not_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        // a folder with its name: reading it fails, and not because it does not exist
        let f = tmp.path().join("state.json");
        fs::create_dir(&f).unwrap();
        let mut s = Store::load_from(&f);
        assert!(s.notice.is_some());
        assert_eq!(s.save_to(&f), Saved::Failed);
        assert!(f.is_dir());
    }

    #[test]
    fn only_one_window_saves() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("state.json");
        assert_eq!(sample("uno").save_to(&f), Saved::Done);
        let mut first = Store::load_from(&f);
        let mut second = Store::load_from(&f);
        first.repos.extend(sample("dos").repos);
        second.repos.extend(sample("tres").repos);
        assert_eq!(second.save_to(&f), Saved::OtherWindow);
        assert_eq!(first.save_to(&f), Saved::Done);
        drop(first);
        // when the first one closes, the second saves without losing its changes
        assert_eq!(second.save_to(&f), Saved::Done);
        drop(second);
        let mut names: Vec<String> = Store::load_from(&f).repos.into_iter().map(|r| r.path).collect();
        names.sort();
        assert_eq!(names, ["dos", "tres", "uno"]);
    }
}

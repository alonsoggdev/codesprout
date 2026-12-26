//! Application state, frame loop, tabs, toolbar, status bar, refresh and notifications.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use codesprout_core::explorer::{self, ColumnMode};
use codesprout_core::{repo as git, wsl, OpHandle, RepoState};
use eframe::egui::{self, pos2, vec2, Align, Align2, Color32, FontId, Key, Layout, Rect, RichText, Sense, Stroke};

use crate::bus::{Bus, BusSender};
use crate::dialogs::{Dialog, FieldFocus};
use crate::icons::{self, Icon};
use crate::repo_state::{RepoTab, View, WORKTREE};
use crate::store::{RepoEntry, Saved, Store, ThemePref};
use crate::theme;
use crate::widgets;

/// Watches a visible repository: Windows' own notifications, or the WSL agent's for repositories
/// inside WSL (Windows gets none there). Dropping it stops watching.
#[allow(dead_code)]
enum Watcher {
    Native(notify::RecommendedWatcher),
    Wsl(wsl::WatchHandle),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warn,
    Error,
}

/// Notice shown in a small modal in the centre of the window. Successes and info close by
/// themselves; warnings and errors stay until closed (`until` is `None`).
pub struct Toast {
    pub text: String,
    pub kind: ToastKind,
    pub until: Option<Instant>,
}

/// Local operation in progress (checkout, commit, merge…), shown in a small modal with a spinner:
/// right away when `immediate`, otherwise only if it takes long enough to be noticed.
pub struct Working {
    pub text: String,
    pub since: Instant,
    pub immediate: bool,
}

/// Network operation in progress (clone, fetch, push…), shown with its git output.
pub struct Progress {
    pub title: String,
    pub lines: Vec<String>,
    pub handle: OpHandle,
    pub done: Option<Result<(), String>>,
    pub started: Instant,
    /// "Ver detalles técnicos" is open: the dialog stays when the operation ends.
    pub details: bool,
    /// Notifications that arrived after it ended, shown here instead of on top.
    pub notes: Vec<(ToastKind, String)>,
}

/// Extra facts gathered on each refresh.
pub struct Checks {
    undo: Option<codesprout_core::history::Undo>,
    /// None when the LFS check was not run this time.
    lfs_missing: Option<bool>,
}

pub struct App {
    pub store: Store,
    pub tabs: Vec<RepoTab>,
    pub active: Option<usize>,
    pub bus: Bus,
    pub busy: Option<String>,
    pub working: Option<Working>,
    pub dialogs: Vec<Dialog>,
    pub field_focus: FieldFocus,
    pub toasts: Vec<Toast>,
    pub progress: Option<Progress>,
    pub git_version: Option<String>,
    pub gcm_version: Option<String>,
    pub lfs_version: Option<String>,
    /// Installed WSL distros, for "Abrir desde Ubuntu" and cloning into WSL.
    pub wsl_distros: Vec<String>,
    /// One watcher per visible repository, with its "change already reported" flag.
    watchers: HashMap<String, (Watcher, Arc<AtomicBool>)>,
    /// WSL watchers still starting up.
    watch_pending: HashSet<String>,
    /// Visible repositories (other than the active one) that changed on disk.
    stale: HashSet<String>,
    pending_refresh: Option<Instant>,
    /// Split screen: the repositories shown side by side (two or more; empty = a single one).
    pub split: Vec<String>,
    pub split_vertical: bool,
    /// Relative size of each pane.
    pub split_weights: Vec<f32>,
    dirty_since: Option<Instant>,
    /// Last change of a commit message that is not saved yet.
    draft_since: Option<Instant>,
    /// Since when the settings cannot be saved because another window has them, and whether the
    /// user knows.
    other_window: Option<(Instant, bool)>,
    /// Whether the pane being drawn is the one with the focus (always, without a split screen).
    pub pane_focused: bool,
    was_focused: bool,
    applied_dark: Option<bool>,
    pub focus_search: bool,
    pub update: crate::updater::UpdateState,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, store: Store) -> Self {
        theme::install_fonts(&cc.egui_ctx);
        codesprout_core::credentials::set_accounts(&store.accounts);
        let mut app = App {
            store,
            tabs: vec![],
            active: None,
            bus: Bus::new(cc.egui_ctx.clone()),
            busy: None,
            working: None,
            dialogs: vec![],
            field_focus: FieldFocus::default(),
            toasts: vec![],
            progress: None,
            git_version: None,
            gcm_version: None,
            lfs_version: None,
            wsl_distros: Vec::new(),
            watchers: HashMap::new(),
            watch_pending: HashSet::new(),
            stale: HashSet::new(),
            pending_refresh: None,
            split: Vec::new(),
            split_vertical: false,
            split_weights: Vec::new(),
            dirty_since: None,
            draft_since: None,
            other_window: None,
            pane_focused: true,
            was_focused: true,
            applied_dark: None,
            focus_search: false,
            update: Default::default(),
        };
        let tabs = app.store.tabs.clone();
        for t in &tabs {
            app.add_tab(PathBuf::from(t));
        }
        if let Some(msg) = app.store.notice.take() {
            app.error_dialog("Ajustes de CodeSprout", &msg);
        }
        let active = app.store.active.clone();
        app.active = active.and_then(|a| app.tabs.iter().position(|t| t.key == a));
        app.split = app.store.split.clone();
        app.split_vertical = app.store.split_vertical;
        app.normalize_split();
        app.bus.spawn(
            || (git::version(), codesprout_core::credentials::gcm_version(), codesprout_core::extras::lfs_version(), wsl::distros()),
            |app, (v, gcm, lfs, distros)| {
                app.gcm_version = gcm;
                app.lfs_version = lfs;
                match v {
                    Ok(v) => {
                        app.check_git_version(&v);
                        app.git_version = Some(v);
                    }
                    // repositories inside WSL use the distro's git, so the app is still useful
                    Err(_) if !distros.is_empty() => app.toast(
                        format!("Git no está instalado en Windows: podrás abrir los repositorios que tengas dentro de {}.", distros.join(" o ")),
                        ToastKind::Warn,
                    ),
                    Err(e) => app.error_dialog("Git no está disponible", &e.to_string()),
                }
                app.wsl_distros = distros;
            },
        );
        if app.active.is_some() {
            app.activate(app.active);
        }
        app
    }

    /// Warns about a git without the fixes for known vulnerabilities. Only on Windows: there git
    /// comes from Git for Windows, whose numbers follow upstream; Linux distributions backport
    /// fixes without changing the version.
    fn check_git_version(&mut self, text: &str) {
        let Some(v) = git::parse_version(text) else { return };
        if v < git::MIN_GIT {
            let (a, b, c) = git::MIN_GIT;
            self.error_dialog("Git demasiado antiguo", &format!("Tienes {}. CodeSprout necesita Git {a}.{b}.{c} o posterior: actualízalo desde https://git-scm.com.", text.trim()));
        } else if cfg!(windows) && !git::has_security_fixes(v) {
            self.toast(format!("Tu Git ({}) tiene vulnerabilidades conocidas al clonar repositorios. Actualízalo desde https://git-scm.com.", text.trim()), ToastKind::Warn);
        }
    }

    /// Git refuses a folder owned by another user: offers to trust it (`safe.directory`).
    pub fn offer_trust(&mut self, dir: PathBuf, trusted: String) {
        let msg = format!("Git no abre «{trusted}» porque pertenece a otro usuario del sistema (es habitual en discos externos, carpetas compartidas o WSL).");
        self.confirm(
            "Carpeta de otro usuario",
            &msg,
            Some("Si confías en ella, se añadirá a safe.directory en tu configuración global de Git.".into()),
            "Confiar y abrir",
            false,
            move |app| {
                let d = dir.clone();
                app.op("Confiar en la carpeta", move || git::trust_directory(&d, &trusted), move |app, _| {
                    app.open_repo(dir);
                    app.refresh(false);
                });
            },
        );
    }

    pub fn sender(&self) -> BusSender {
        self.bus.sender()
    }

    // ---------------------------------------------------------------- persistence

    pub fn persist(&mut self) {
        self.sync_store();
        if self.dirty_since.is_none() {
            self.dirty_since = Some(Instant::now());
        }
    }

    fn sync_store(&mut self) {
        codesprout_core::credentials::set_accounts(&self.store.accounts);
        self.store.tabs = self.tabs.iter().map(|t| t.key.clone()).collect();
        self.store.active = self.active.and_then(|i| self.tabs.get(i)).map(|t| t.key.clone());
        self.store.split = self.split.clone();
        self.store.split_vertical = self.split_vertical;
        for t in &self.tabs {
            match t.draft() {
                Some(m) => self.store.drafts.insert(t.key.clone(), m.to_string()),
                None => self.store.drafts.remove(&t.key),
            };
        }
    }

    pub fn save_now(&mut self) {
        self.sync_store();
        self.dirty_since = None;
        self.draft_since = None;
        if self.store.save() != Saved::OtherWindow {
            self.other_window = None;
            return;
        }
        // it may be closing, as when the app restarts to update: try again, and tell if it goes on
        self.dirty_since = Some(Instant::now() + Duration::from_secs(2));
        let (since, told) = self.other_window.unwrap_or((Instant::now(), false));
        let tell = !told && since.elapsed() > Duration::from_secs(5);
        self.other_window = Some((since, told || tell));
        if tell {
            self.toast("Hay otra ventana de CodeSprout abierta. Mientras lo esté, los ajustes, las pestañas y los borradores de esta no se guardarán.", ToastKind::Warn);
        }
    }

    /// A commit message has changed: it is saved after a pause, not on every key.
    pub fn draft_changed(&mut self) {
        self.draft_since = Some(Instant::now());
    }

    // ---------------------------------------------------------------- notifications

    pub fn toast(&mut self, text: impl Into<String>, kind: ToastKind) {
        if let Some(p) = self.progress.as_mut().filter(|p| matches!(p.done, Some(Ok(())))) {
            p.notes.push((kind, text.into()));
            return;
        }
        let until = match kind {
            ToastKind::Error | ToastKind::Warn => None,
            _ => Some(Instant::now() + Duration::from_millis(2200)),
        };
        self.toasts.push(Toast { text: text.into(), kind, until });
        if self.toasts.len() > 5 {
            self.toasts.remove(0);
        }
    }

    pub fn ok(&mut self, text: impl Into<String>) {
        self.toast(text, ToastKind::Success);
    }

    pub fn error_dialog(&mut self, title: &str, msg: &str) {
        self.dialogs.push(Dialog::error(title, msg));
    }

    // ---------------------------------------------------------------- tabs

    /// Adds a tab at the end, with the commit message that was left half written.
    fn add_tab(&mut self, path: PathBuf) {
        let mut t = RepoTab::new(path);
        t.message = self.store.drafts.get(&t.key).cloned().unwrap_or_default();
        self.tabs.push(t);
    }

    pub fn tab(&self) -> Option<&RepoTab> {
        self.active.and_then(|i| self.tabs.get(i))
    }

    pub fn tab_mut(&mut self) -> Option<&mut RepoTab> {
        self.active.and_then(move |i| self.tabs.get_mut(i))
    }

    pub fn tab_by_key(&mut self, key: &str) -> Option<&mut RepoTab> {
        self.tabs.iter_mut().find(|t| t.key == key)
    }

    pub fn active_key(&self) -> Option<String> {
        self.tab().map(|t| t.key.clone())
    }

    pub fn active_path(&self) -> Option<PathBuf> {
        self.tab().map(|t| t.path.clone())
    }

    pub fn activate(&mut self, idx: Option<usize>) {
        let prev = self.active_key();
        self.active = idx.filter(|&i| i < self.tabs.len());
        if let (Some(key), true) = (self.active_key(), self.split.len() >= 2) {
            // a repository that is not on screen takes the place of the focused pane's
            if !self.split.contains(&key) {
                let at = prev.and_then(|p| self.split.iter().position(|k| *k == p)).unwrap_or(0);
                self.split[at] = key;
            }
        }
        self.normalize_split();
        self.persist();
        self.watch_visible();
        if self.active.is_some() {
            self.refresh(false);
            // panes that have not loaded yet (after restoring a split screen)
            for key in self.visible_keys() {
                if let Some(i) = self.tabs.iter().position(|t| t.key == key) {
                    if self.active != Some(i) && self.tabs[i].status.is_none() {
                        self.refresh_tab(i, false);
                    }
                }
            }
        }
    }

    // ---------------------------------------------------------------- split screen

    pub const MAX_PANES: usize = 4;

    /// Repositories on screen: every pane when the screen is split, else the active one.
    pub fn visible_keys(&self) -> Vec<String> {
        if self.active.is_some() && self.split.len() >= 2 {
            self.split.clone()
        } else {
            self.active_key().into_iter().collect()
        }
    }

    /// Keeps the split consistent with the open tabs: no closed or repeated repositories, at least
    /// two panes (otherwise there is no split) and the active repository among them.
    pub fn normalize_split(&mut self) {
        let mut seen = HashSet::new();
        let tabs: HashSet<&String> = self.tabs.iter().map(|t| &t.key).collect();
        self.split.retain(|k| tabs.contains(k) && seen.insert(k.clone()));
        self.split.truncate(Self::MAX_PANES);
        if self.split.len() < 2 {
            self.split.clear();
        } else if let Some(key) = self.active_key() {
            if !self.split.contains(&key) {
                self.split[0] = key;
            }
        }
        if self.split_weights.len() != self.split.len() {
            self.split_weights = vec![1.0; self.split.len()];
        }
    }

    /// Splits the screen to show tab `idx` next to the current repository.
    pub fn split_with(&mut self, idx: usize) {
        let Some(key) = self.tabs.get(idx).map(|t| t.key.clone()) else { return };
        if self.split.len() < 2 {
            let Some(cur) = self.active_key() else { return };
            if cur == key {
                return;
            }
            self.split = vec![cur, key];
        } else if !self.split.contains(&key) {
            if self.split.len() >= Self::MAX_PANES {
                return self.toast(format!("Como máximo {} repositorios a la vez.", Self::MAX_PANES), ToastKind::Info);
            }
            self.split.push(key);
        }
        self.split_weights.clear();
        self.activate(Some(idx));
    }

    /// Takes a repository off the split screen (it stays open as a tab).
    pub fn unsplit(&mut self, key: &str) {
        self.split.retain(|k| k != key);
        if self.active_key().as_deref() == Some(key) {
            let next = self.split.first().and_then(|k| self.tabs.iter().position(|t| &t.key == k));
            if let Some(i) = next {
                self.active = Some(i);
            }
        }
        self.split_weights.clear();
        self.normalize_split();
        self.persist();
        self.watch_visible();
    }

    pub fn close_split(&mut self) {
        self.split.clear();
        self.split_weights.clear();
        self.persist();
        self.watch_visible();
    }

    pub fn add_repo_entry(&mut self, path: &Path) {
        let key = path.to_string_lossy().into_owned();
        self.store.repos.retain(|r| !same_path(&r.path, &key));
        let name = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| key.clone());
        self.store.repos.insert(0, RepoEntry { path: key, name });
        self.persist();
    }

    /// Opens (or switches to) the repository containing `dir`.
    pub fn open_repo(&mut self, dir: PathBuf) {
        self.bus.spawn(
            move || git::resolve_repo(&dir).map_err(|e| (dir, e)),
            |app, r| match r {
                Ok(p) => app.open_resolved(p),
                Err((dir, e)) => match git::dubious_dir(&e.to_string()) {
                    Some(trusted) => app.offer_trust(dir, trusted),
                    None => app.git_error(e),
                },
            },
        );
    }

    /// Shows an error from git; when a WSL distro lacks git, offers to install it.
    pub fn git_error(&mut self, e: anyhow::Error) {
        match e.downcast_ref::<wsl::GitMissing>() {
            Some(m) => {
                let distro = m.distro.clone();
                self.confirm(
                    &format!("{distro} no tiene Git"),
                    &e.to_string(),
                    Some("Se abrirá una consola de la distribución que instala Git; te pedirá tu contraseña de sudo. Cuando termine, vuelve a abrir el repositorio.".into()),
                    "Instalar Git",
                    false,
                    move |_| crate::actions::install_git_in_wsl(&distro),
                );
            }
            None => self.toast(e.to_string(), ToastKind::Error),
        }
    }

    pub fn open_resolved(&mut self, p: PathBuf) {
        self.add_repo_entry(&p);
        let key = p.to_string_lossy().into_owned();
        let idx = match self.tabs.iter().position(|t| same_path(&t.key, &key)) {
            Some(i) => i,
            None => {
                self.add_tab(p);
                self.tabs.len() - 1
            }
        };
        self.activate(Some(idx));
    }

    pub fn close_tab(&mut self, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        // keeps its half-written commit message
        self.sync_store();
        let closed = self.tabs.remove(idx).key;
        let was_split = self.split.contains(&closed);
        self.split.retain(|k| *k != closed);
        self.split_weights.clear();
        let next = match self.active {
            Some(a) if a == idx => {
                if self.tabs.is_empty() {
                    None
                } else {
                    Some(idx.min(self.tabs.len() - 1))
                }
            }
            Some(a) if a > idx => Some(a - 1),
            other => other,
        };
        // closing a pane's repository leaves the focus on one of the panes that remain
        let next = if was_split && self.active == Some(idx) {
            self.split.first().and_then(|k| self.tabs.iter().position(|t| &t.key == k)).or(next)
        } else {
            next
        };
        self.activate(next);
    }

    pub fn remove_repo(&mut self, path: &str) {
        self.store.repos.retain(|r| r.path != path);
        if let Some(i) = self.tabs.iter().position(|t| t.key == path) {
            self.close_tab(i);
        }
        self.store.drafts.remove(path);
        self.persist();
    }

    // ---------------------------------------------------------------- file watcher

    /// Watches every repository on screen and stops watching the rest.
    fn watch_visible(&mut self) {
        let visible = self.visible_keys();
        self.watchers.retain(|k, _| visible.contains(k));
        self.watch_pending.retain(|k| visible.contains(k));
        for key in visible {
            if self.watchers.contains_key(&key) || self.watch_pending.contains(&key) {
                continue;
            }
            let sender = self.sender();
            let flag = Arc::new(AtomicBool::new(false));
            let (f, k) = (flag.clone(), key.clone());
            let changed = move || {
                if !f.swap(true, Ordering::SeqCst) {
                    let k = k.clone();
                    sender.send(move |app| app.on_fs_change(&k));
                }
            };
            if wsl::locate(Path::new(&key)).is_some() {
                // may have to start the distro: off the UI thread
                self.watch_pending.insert(key.clone());
                let path = PathBuf::from(&key);
                self.bus.spawn(
                    move || wsl::watch(&path, changed),
                    move |app, r| {
                        if !app.watch_pending.remove(&key) {
                            return;
                        }
                        if let Ok(Some(h)) = r {
                            app.watchers.insert(key, (Watcher::Wsl(h), flag));
                        }
                    },
                );
                continue;
            }
            let w = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                let Ok(ev) = res else { return };
                if ev.paths.iter().any(|p| codesprout_wsl::is_relevant_change(&p.to_string_lossy())) {
                    changed();
                }
            });
            if let Ok(mut w) = w {
                use notify::Watcher as _;
                if w.watch(Path::new(&key), notify::RecursiveMode::Recursive).is_ok() {
                    self.watchers.insert(key, (Watcher::Native(w), flag));
                }
            }
        }
    }

    fn on_fs_change(&mut self, key: &str) {
        if let Some((_, flag)) = self.watchers.get(key) {
            flag.store(false, Ordering::SeqCst);
        }
        let active = self.active_key();
        if active.as_deref() == Some(key) {
            self.pending_refresh = Some(Instant::now() + Duration::from_millis(350));
        } else if self.visible_keys().iter().any(|k| k == key) {
            self.stale.insert(key.to_string());
            self.pending_refresh.get_or_insert(Instant::now() + Duration::from_millis(350));
        }
    }

    pub fn schedule_refresh(&mut self, ms: u64) {
        self.pending_refresh = Some(Instant::now() + Duration::from_millis(ms));
    }

    // ---------------------------------------------------------------- refresh

    pub fn refresh(&mut self, full: bool) {
        if let Some(i) = self.active {
            self.refresh_tab(i, full);
        }
    }

    /// Refreshes every repository on screen (all the panes when the screen is split).
    pub fn refresh_visible(&mut self, full: bool) {
        for key in self.visible_keys() {
            if let Some(i) = self.tabs.iter().position(|t| t.key == key) {
                self.refresh_tab(i, full);
            }
        }
    }

    pub fn refresh_tab(&mut self, idx: usize, full: bool) {
        let max = self.store.settings.max_commits;
        let all = self.store.settings.all_branches;
        let order = self.store.settings.commit_order;
        // one commit per row next to its text, so always chronological
        let mode = ColumnMode::Chronological;
        let Some(t) = self.tabs.get_mut(idx) else { return };
        if t.refreshing {
            t.refresh_again = true;
            t.refresh_full |= full;
            return;
        }
        t.refreshing = true;
        // loaded in another order (the setting changed while this repository was not on screen)
        let full = full || (t.loaded && t.loaded_order != Some(order));
        let path = t.path.clone();
        let key = t.key.clone();
        let old_sig = t.refs.as_ref().map(|r| r.sig.clone());
        let loaded = t.loaded;
        let old_commits = t.commits.clone();
        let had_worktree = t.layout.worktree.is_some();
        let need_template = t.template.is_none();
        let check_lfs = !t.lfs_checked;
        self.bus.spawn(
            move || -> anyhow::Result<_> {
                let status = git::status(&path)?;
                let refs = git::refs(&path)?;
                let reload = full || !loaded || Some(&refs.sig) != old_sig.as_ref();
                let commits = if reload { Arc::new(git::log_ordered(&path, max, all, order)?) } else { old_commits };
                let wt = status.change_count() > 0;
                let layout =
                    if reload || wt != had_worktree { Some(Arc::new(explorer::layout(&commits, &refs, wt, mode))) } else { None };
                let flow = codesprout_core::flow::config(&path);
                let template = if need_template { codesprout_core::extras::commit_template(&path) } else { None };
                let checks = Checks {
                    undo: codesprout_core::history::last_undo(&path),
                    lfs_missing: check_lfs.then(|| codesprout_core::extras::lfs_missing(&path)),
                };
                Ok((status, refs, reload.then_some(commits), layout, flow, template, checks))
            },
            move |app, r| {
                let reloaded = matches!(&r, Ok((_, _, Some(_), ..)));
                app.apply_refresh(&key, r);
                if reloaded {
                    if let Some(t) = app.tab_by_key(&key) {
                        t.loaded_order = Some(order);
                    }
                }
            },
        );
    }

    #[allow(clippy::type_complexity)]
    fn apply_refresh(
        &mut self,
        key: &str,
        r: anyhow::Result<(
            codesprout_core::Status,
            codesprout_core::Refs,
            Option<Arc<Vec<codesprout_core::Commit>>>,
            Option<Arc<explorer::Layout>>,
            Option<codesprout_core::flow::FlowConfig>,
            Option<String>,
            Checks,
        )>,
    ) {
        let Some(idx) = self.tabs.iter().position(|t| t.key == key) else { return };
        let on_screen = self.visible_keys().iter().any(|k| k == key);
        let t = &mut self.tabs[idx];
        t.refreshing = false;
        let mut warnings = Vec::new();
        match r {
            Err(e) => {
                let msg = e.to_string();
                // offer to trust the folder once, not on every refresh
                if t.error.is_none() {
                    if let Some(dir) = git::dubious_dir(&msg) {
                        let p = t.path.clone();
                        warnings.push(Box::new(move |app: &mut App| app.offer_trust(p, dir)) as Box<dyn FnOnce(&mut App)>);
                    }
                }
                t.error = Some(msg);
            }
            Ok((status, refs, commits, layout, flow, template, checks)) => {
                // submodules that just stopped matching their recorded commit (after a checkout or pull)
                let before = t.status.as_ref().map(|s| s.stale_submodules.clone()).unwrap_or_default();
                let new: Vec<String> = status.stale_submodules.iter().filter(|p| !before.contains(p)).cloned().collect();
                if t.status.is_some() && !new.is_empty() {
                    let msg = format!(
                        "{} no {} en el commit que registra el repositorio. Actualízalos desde «Submódulos» o, si no, no confirmes ese cambio.",
                        new.join(", "),
                        if new.len() == 1 { "está" } else { "están" }
                    );
                    warnings.push(Box::new(move |app: &mut App| app.toast(msg, ToastKind::Warn)));
                }
                if let Some(missing) = checks.lfs_missing {
                    t.lfs_checked = true;
                    if missing {
                        let msg = "Este repositorio usa Git LFS pero no está instalado: verás punteros en vez de los archivos, y si los confirmas sustituirás los reales. Instala git-lfs (https://git-lfs.com).";
                        warnings.push(Box::new(move |app: &mut App| app.toast(msg, ToastKind::Warn)));
                    }
                }
                t.undo = checks.undo;
                let had_conflicts = t.status.as_ref().is_some_and(|s| !s.conflicted.is_empty());
                if !had_conflicts && !status.conflicted.is_empty() {
                    let first = status.conflicted[0].path.clone();
                    t.sel = crate::repo_state::FileSel {
                        list: Some(crate::repo_state::ListKind::Conflicted),
                        paths: [first.clone()].into(),
                        focus: Some(first.clone()),
                        anchor: Some(first.clone()),
                    };
                    t.last_focus = Some(first);
                }
                if status.state.is_none() {
                    t.merge_prefilled = false;
                    if t.merge_prefill.as_ref().is_some_and(|m| *m == t.message) {
                        t.message.clear();
                    }
                    t.merge_prefill = None;
                } else if status.state != Some(RepoState::Rebase)
                    && !status.merge_msg.is_empty()
                    && t.message.trim().is_empty()
                    && !t.merge_prefilled
                {
                    t.message = status.merge_msg.clone();
                    t.merge_prefill = Some(status.merge_msg.clone());
                    t.merge_prefilled = true;
                }
                if t.amend && t.amend_at.as_ref() != Some(&(status.branch.clone(), status.oid.clone())) {
                    t.stop_amending();
                }
                t.status = Some(status);
                t.refs = Some(refs);
                t.flow = flow;
                if template.is_some() {
                    t.template = template;
                }
                if let Some(c) = commits {
                    t.commit_index = c.iter().enumerate().map(|(i, c)| (c.hash.clone(), i)).collect();
                    t.commits = c;
                    t.loaded = true;
                }
                if let Some(l) = layout {
                    t.layout = l;
                }
                t.error = None;
                t.rebuild_ref_map();
                t.prune_selection();
            }
        }
        for w in warnings {
            w(self);
        }
        let again = std::mem::take(&mut self.tabs[idx].refresh_again);
        let full = std::mem::take(&mut self.tabs[idx].refresh_full);
        if on_screen {
            // the pane's repository may not be the active one: act on it for a moment
            let prev = self.active.replace(idx);
            self.after_refresh();
            self.active = prev;
        }
        if again {
            self.refresh_tab(idx, full);
        }
    }

    /// Keeps selections, details and diffs consistent with fresh data.
    pub fn after_refresh(&mut self) {
        let Some(t) = self.tab_mut() else { return };
        if t.status.is_none() {
            return;
        }
        let valid = |t: &RepoTab, h: &str| {
            h == WORKTREE && t.layout.worktree.is_some()
                || t.commit_index.contains_key(h)
                || t.refs.as_ref().is_some_and(|r| r.stashes.iter().any(|s| s.hash == h))
        };
        if t.selected.as_ref().is_some_and(|h| !valid(t, h)) {
            t.selected = None;
        }
        if t.compare_with.as_ref().is_some_and(|h| !valid(t, h)) {
            t.compare_with = None;
        }
        if t.selected.is_none() {
            t.selected = t.refs.as_ref().and_then(|r| r.head.clone()).filter(|h| t.commit_index.contains_key(h));
            if t.selected.is_some() && !t.explorer.initialized {
                t.explorer.center_on = t.selected.clone();
            }
        }
        let key = t.key.clone();
        let view = t.view;
        let sel = t.selected.clone();
        let need_detail = sel.as_ref().is_some_and(|h| h != WORKTREE && t.detail.as_ref().map(|d| &d.hash) != Some(h));
        match view {
            View::History => {
                if need_detail {
                    self.load_detail(&key, sel.unwrap());
                }
            }
            View::Changes => self.load_changes_diff(&key),
            _ => {}
        }
    }

    // ---------------------------------------------------------------- frame

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if !self.dialogs.is_empty() || self.progress.is_some() || self.working.is_some() || !self.toasts.is_empty() {
            return;
        }
        let (f5, t, w, one, two, tab, shift, f) = ctx.input_mut(|i| {
            let m = egui::Modifiers::COMMAND;
            (
                i.consume_key(egui::Modifiers::NONE, Key::F5),
                i.consume_key(m, Key::T),
                i.consume_key(m, Key::W),
                i.consume_key(m, Key::Num1),
                i.consume_key(m, Key::Num2),
                i.consume_key(m, Key::Tab) || i.consume_key(m | egui::Modifiers::SHIFT, Key::Tab),
                i.modifiers.shift,
                i.consume_key(m, Key::F),
            )
        });
        if f5 {
            self.refresh_visible(true);
        }
        if t {
            self.activate(None);
        }
        if w {
            if let Some(i) = self.active {
                self.close_tab(i);
            }
        }
        if one {
            self.set_view(View::Changes);
        }
        if two {
            self.set_view(View::History);
        }
        if tab && self.active.is_some() && self.split.len() >= 2 {
            // with a split screen the shortcut moves the focus between panes
            let n = self.split.len();
            let i = self.active_key().and_then(|k| self.split.iter().position(|p| *p == k)).unwrap_or(0);
            let key = self.split[if shift { (i + n - 1) % n } else { (i + 1) % n }].clone();
            let at = self.tabs.iter().position(|t| t.key == key);
            self.activate(at);
        } else if tab && self.tabs.len() > 1 {
            let n = self.tabs.len();
            let i = self.active.unwrap_or(0);
            self.activate(Some(if shift { (i + n - 1) % n } else { (i + 1) % n }));
        }
        if f && self.active.is_some() {
            self.set_view(View::History);
            self.focus_search = true;
        }
    }

    pub fn set_view(&mut self, view: View) {
        let Some(t) = self.tab_mut() else { return };
        t.view = view;
        let key = t.key.clone();
        match view {
            View::Changes => {
                t.prune_selection();
                self.load_changes_diff(&key);
            }
            View::History => self.after_refresh(),
            View::Reflog => self.load_reflog(&key),
            View::Submodules => self.load_submodules(&key),
            View::Worktrees => self.load_worktrees(&key),
            View::Lfs => self.load_lfs(&key),
            View::PullRequests => self.load_prs(&key),
            _ => {}
        }
    }

    fn apply_theme(&mut self, ctx: &egui::Context) {
        let dark = match self.store.settings.theme {
            ThemePref::Dark => true,
            ThemePref::Light => false,
            ThemePref::System => ctx.system_theme().map_or(true, |t| t == egui::Theme::Dark),
        };
        if self.applied_dark != Some(dark) {
            theme::apply(ctx, dark);
            self.applied_dark = Some(dark);
        }
    }

    fn tick(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        // window focus -> refresh (catches changes made in other tools)
        let focused = ctx.input(|i| i.focused);
        if focused && !self.was_focused {
            self.stale.extend(self.visible_keys());
            self.schedule_refresh(60);
        }
        self.was_focused = focused;
        if let Some(at) = self.pending_refresh {
            if now >= at && self.busy.is_none() {
                self.pending_refresh = None;
                self.refresh(false);
                for key in std::mem::take(&mut self.stale) {
                    if let Some(i) = self.tabs.iter().position(|t| t.key == key) {
                        if self.active != Some(i) {
                            self.refresh_tab(i, false);
                        }
                    }
                }
            } else {
                ctx.request_repaint_after(at.saturating_duration_since(now) + Duration::from_millis(5));
            }
        }
        // auto fetch
        let min = self.store.settings.auto_fetch_min;
        if min > 0 && self.busy.is_none() && self.progress.is_none() {
            if let Some(t) = self.tab_mut() {
                let has_remotes = t.refs.as_ref().is_some_and(|r| !r.remotes.is_empty());
                if has_remotes && t.last_fetch.elapsed() >= Duration::from_secs(min as u64 * 60) {
                    t.last_fetch = Instant::now();
                    let path = t.path.clone();
                    self.busy = Some("Fetch automático".into());
                    self.bus.spawn(
                        move || git::fetch(&path, None, true, None),
                        |app, _r| {
                            app.busy = None;
                            app.refresh(false);
                        },
                    );
                }
            }
            ctx.request_repaint_after(Duration::from_secs(30));
        }
        if self.dirty_since.is_some_and(|d| d.elapsed() > Duration::from_millis(600)) {
            self.save_now();
        } else if self.dirty_since.is_some() {
            ctx.request_repaint_after(Duration::from_millis(650));
        }
        let pause = Duration::from_secs(2);
        if self.draft_since.is_some_and(|d| d.elapsed() >= pause) {
            self.save_now();
        } else if self.draft_since.is_some() {
            ctx.request_repaint_after(pause);
        }
        self.toasts.retain(|t| t.until.is_none_or(|u| u > now));
        if let Some(t) = self.toasts.iter().filter_map(|t| t.until).min() {
            ctx.request_repaint_after(t.saturating_duration_since(now));
        }
        // folders dropped on the window
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        // not with a dialog open: it is about the active repository, which would change under it
        if let Some(p) = dropped.into_iter().next().filter(|_| self.dialogs.is_empty()) {
            self.open_repo(p);
        }
    }

    fn tab_bar(&mut self, ctx: &egui::Context) {
        let c = theme::p();
        egui::TopBottomPanel::top("tabs").exact_height(38.0).frame(egui::Frame::new().fill(c.bg).inner_margin(egui::Margin::symmetric(8, 0))).show(ctx, |ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let mut activate = None;
                let mut close = None;
                let mut split_add: Option<usize> = None;
                let mut unsplit: Option<String> = None;
                // tabs are reordered by dragging them: (dragged tab, pointer x) and every tab's centre
                let mut dragging: Option<(usize, f32)> = None;
                let mut centres = Vec::with_capacity(self.tabs.len());
                for (i, t) in self.tabs.iter().enumerate() {
                    let active = self.active == Some(i);
                    let in_split = self.split.len() >= 2 && self.split.contains(&t.key);
                    let name = t.name();
                    let dirty = t.change_count() > 0;
                    let font = FontId::proportional(13.0);
                    let w = ui.painter().layout_no_wrap(name.clone(), font.clone(), c.text).size().x;
                    let (rect, _) = ui.allocate_exact_size(vec2((w + 64.0).min(240.0), 30.0), Sense::hover());
                    // the id follows the repository, not the position, so a drag survives the reorder
                    let resp = ui.interact(rect, egui::Id::new(("tab", &t.key)), Sense::click_and_drag());
                    centres.push(rect.center().x);
                    if resp.dragged() {
                        if let Some(p) = resp.interact_pointer_pos() {
                            dragging = Some((i, p.x));
                        }
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                    }
                    let fill = if active || resp.dragged() { c.surface } else if resp.hovered() || in_split { c.hover } else { Color32::TRANSPARENT };
                    ui.painter().rect_filled(rect, egui::CornerRadius { nw: 7, ne: 7, sw: 0, se: 0 }, fill);
                    if active {
                        ui.painter().line_segment([rect.left_top() + vec2(6.0, 0.5), rect.right_top() + vec2(-6.0, 0.5)], Stroke::new(2.0_f32, c.accent));
                    } else if in_split {
                        // on screen next to the active one
                        ui.painter().line_segment([rect.left_top() + vec2(6.0, 0.5), rect.right_top() + vec2(-6.0, 0.5)], Stroke::new(2.0_f32, theme::with_alpha(c.accent, 110)));
                    }
                    icons::paint(ui.painter(), Rect::from_center_size(pos2(rect.min.x + 15.0, rect.center().y), vec2(13.0, 13.0)), Icon::Box, if active { c.accent } else { c.muted });
                    let text_rect = Rect::from_min_max(pos2(rect.min.x + 27.0, rect.min.y), pos2(rect.max.x - 34.0, rect.max.y));
                    ui.painter().with_clip_rect(text_rect).text(
                        pos2(text_rect.min.x, rect.center().y),
                        Align2::LEFT_CENTER,
                        &name,
                        font,
                        if active { c.text } else { c.text2 },
                    );
                    if dirty {
                        ui.painter().circle_filled(pos2(rect.max.x - 30.0, rect.center().y), 3.0, c.yellow);
                    }
                    let close_rect = Rect::from_center_size(pos2(rect.max.x - 14.0, rect.center().y), vec2(18.0, 18.0));
                    // the tab takes the click; on the "x" it closes the tab
                    let over_close = resp.hover_pos().is_some_and(|p| close_rect.contains(p));
                    if over_close {
                        ui.painter().rect_filled(close_rect, 4.0, c.active);
                    }
                    if resp.hovered() || active {
                        icons::paint(ui.painter(), close_rect.shrink(5.0), Icon::Close, c.muted);
                    }
                    let clicked_close = resp.clicked() && resp.interact_pointer_pos().is_some_and(|p| close_rect.contains(p));
                    if clicked_close || resp.middle_clicked() {
                        close = Some(i);
                    } else if resp.clicked() {
                        activate = Some(i);
                    }
                    let path = t.key.clone();
                    let can_split = !active || self.split.len() >= 2;
                    resp.on_hover_text(&path).context_menu(|ui| {
                        if ui.button("Cerrar pestaña").clicked() {
                            close = Some(i);
                            ui.close_menu();
                        }
                        if in_split {
                            if ui.button("Quitar de la pantalla dividida").clicked() {
                                unsplit = Some(path.clone());
                                ui.close_menu();
                            }
                        } else if can_split && ui.button("Abrir en pantalla dividida").clicked() {
                            split_add = Some(i);
                            ui.close_menu();
                        }
                        if ui.button("Mostrar en el explorador").clicked() {
                            let _ = open::that(&path);
                            ui.close_menu();
                        }
                        if ui.button("Abrir terminal aquí").clicked() {
                            crate::actions::open_terminal(Path::new(&path));
                            ui.close_menu();
                        }
                        if ui.button("Copiar ruta").clicked() {
                            ui.ctx().copy_text(path.clone());
                            ui.close_menu();
                        }
                    });
                }
                let home_active = self.active.is_none();
                let (rect, resp) = ui.allocate_exact_size(vec2(32.0, 30.0), Sense::click());
                if home_active || resp.hovered() {
                    ui.painter().rect_filled(rect, egui::CornerRadius { nw: 7, ne: 7, sw: 0, se: 0 }, if home_active { c.surface } else { c.hover });
                }
                icons::paint(ui.painter(), rect.shrink(9.0), if self.tabs.is_empty() { Icon::Home } else { Icon::Plus }, c.text2);
                if resp.on_hover_text("Repositorios (Ctrl+T)").clicked() {
                    activate = None;
                    self.activate(None);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let n = self.store.accounts.len();
                    let label = if n == 0 { "Iniciar sesión".to_string() } else { widgets::plural(n, "cuenta", "cuentas") };
                    if widgets::icon_text_button(ui, Icon::User, &label, true).clicked() {
                        self.dialogs.push(Dialog::accounts());
                    }
                    ui.add_space(6.0);
                    self.update_button(ui);
                    ui.add_space(6.0);
                    self.split_button(ui, &mut split_add, &mut unsplit);
                });
                if let Some((from, x)) = dragging {
                    let to = centres.iter().enumerate().filter(|&(j, &cx)| j != from && cx < x).count();
                    if to != from {
                        let active_key = self.tab().map(|t| t.key.clone());
                        let tab = self.tabs.remove(from);
                        self.tabs.insert(to, tab);
                        self.active = active_key.and_then(|k| self.tabs.iter().position(|t| t.key == k));
                        self.persist();
                    }
                }
                if let Some(i) = split_add {
                    self.split_with(i);
                } else if let Some(k) = unsplit {
                    self.unsplit(&k);
                } else if let Some(i) = close {
                    self.close_tab(i);
                } else if let Some(i) = activate {
                    if self.active != Some(i) {
                        self.activate(Some(i));
                    }
                }
            });
        });
    }

    /// Tab bar button that splits the screen to see several repositories at once.
    fn split_button(&mut self, ui: &mut egui::Ui, add: &mut Option<usize>, remove: &mut Option<String>) {
        if self.active.is_none() || self.tabs.len() < 2 && self.split.len() < 2 {
            return;
        }
        let splitted = self.split.len() >= 2;
        let id = egui::Id::new("split-menu");
        let label = if splitted { format!("{} paneles", self.split.len()) } else { "Dividir".to_string() };
        let resp = widgets::icon_text_button(ui, Icon::Split, &label, true).on_hover_text("Ver varios repositorios a la vez");
        if resp.clicked() {
            ui.memory_mut(|m| m.toggle_popup(id));
        }
        let others: Vec<(usize, String)> =
            self.tabs.iter().enumerate().filter(|(_, t)| !self.split.contains(&t.key) && self.active_key().as_ref() != Some(&t.key) || splitted && !self.split.contains(&t.key)).map(|(i, t)| (i, t.name())).collect();
        let mut close_split = false;
        let mut vertical = self.split_vertical;
        egui::popup_below_widget(ui, id, &resp, egui::PopupCloseBehavior::CloseOnClickOutside, |ui| {
            ui.set_min_width(220.0);
            if !others.is_empty() && self.split.len() < Self::MAX_PANES {
                ui.label(widgets::muted(if splitted { "Añadir un panel" } else { "Mostrar junto a" }));
                for (i, name) in &others {
                    if ui.button(name).clicked() {
                        *add = Some(*i);
                        ui.memory_mut(|m| m.close_popup());
                    }
                }
            }
            if splitted {
                if !others.is_empty() {
                    ui.separator();
                }
                ui.label(widgets::muted("Disposición"));
                if ui.selectable_label(!vertical, "Lado a lado").clicked() {
                    vertical = false;
                }
                if ui.selectable_label(vertical, "Uno encima de otro").clicked() {
                    vertical = true;
                }
                ui.separator();
                if ui.button("Cerrar la división").clicked() {
                    close_split = true;
                    ui.memory_mut(|m| m.close_popup());
                }
            }
        });
        let _ = remove;
        if vertical != self.split_vertical {
            self.split_vertical = vertical;
            self.persist();
        }
        if close_split {
            self.close_split();
        }
    }

    fn toolbar(&mut self, ctx: &egui::Context) {
        let c = theme::p();
        let Some(t) = self.tab() else { return };
        let busy = self.busy.is_some();
        let ready = t.status.is_some();
        let n = t.change_count();
        let has_head = t.has_head();
        let remotes = t.refs.as_ref().map_or(0, |r| r.remotes.len());
        let cur = t.refs.as_ref().and_then(|r| r.current_local()).cloned();
        let branch_label = t.branch_label();
        let name = t.name();
        let flow_ready = t.flow.is_some();
        let has_hosting = t.prs.remote.is_some();
        let undo_tip = t.undo.as_ref().map_or("No hay nada que deshacer".to_string(), |u| format!("Deshacer «{}»", u.action));
        let can_undo = t.undo.is_some();
        let mut action: Option<&'static str> = None;
        egui::TopBottomPanel::top("toolbar")
            .exact_height(62.0)
            .frame(egui::Frame::new().fill(c.surface).inner_margin(egui::Margin::symmetric(10, 4)).stroke(Stroke::new(1.0_f32, c.border)))
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let mut tb = |ui: &mut egui::Ui, icon: Icon, label: &str, badge: Option<u32>, enabled: bool, tip: &str, id: &'static str| {
                        if tool_button(ui, icon, label, badge, enabled, tip).clicked() {
                            action = Some(id);
                        }
                    };
                    let no_remote = "No hay remotos configurados";
                    tb(ui, Icon::Commit, "Commit", (n > 0).then_some(n as u32), ready, "Ir a los cambios (Ctrl+1)", "commit");
                    tb(ui, Icon::Pull, "Pull", cur.as_ref().map(|b| b.behind).filter(|&b| b > 0), !busy && remotes > 0, if remotes > 0 { "Traer y fusionar cambios del remoto" } else { no_remote }, "pull");
                    tb(ui, Icon::Push, "Push", cur.as_ref().map(|b| b.ahead).filter(|&a| a > 0), !busy && remotes > 0, if remotes > 0 { "Enviar commits al remoto" } else { no_remote }, "push");
                    tb(ui, Icon::Fetch, "Fetch", None, !busy && remotes > 0, if remotes > 0 { "Descargar novedades de todos los remotos" } else { no_remote }, "fetch");
                    separator(ui);
                    tb(ui, Icon::Branch, "Rama", None, !busy && has_head, "Nueva rama", "branch");
                    tb(ui, Icon::Merge, "Merge", None, !busy && has_head, "Fusionar otra rama en la actual", "merge");
                    tb(ui, Icon::Stash, "Stash", None, !busy && n > 0 && has_head, "Guardar los cambios temporalmente", "stash");
                    tb(ui, Icon::Discard, "Descartar", None, !busy && n > 0, "Descartar todos los cambios", "discard");
                    tb(ui, Icon::Undo, "Deshacer", None, !busy && can_undo, &undo_tip, "undo");
                    separator(ui);
                    tb(ui, Icon::Flow, "Flow", None, !busy && has_head, if flow_ready { "git-flow: features, releases y hotfixes" } else { "Inicializar git-flow" }, "flow");
                    tb(ui, Icon::PullRequest, "Pull request", None, !busy && has_head, if has_hosting { "Crear una pull request" } else { "Crear una pull request (GitHub, GitLab, Bitbucket, Azure)" }, "pr");
                    tb(ui, Icon::Terminal, "Terminal", None, true, "Abrir un terminal en el repositorio", "terminal");
                    tb(ui, Icon::Folder, "Explorador", None, true, "Abrir la carpeta", "folder");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        tb(ui, Icon::Settings, "Ajustes", None, true, "Ajustes", "settings");
                        tb(ui, Icon::Refresh, "Actualizar", None, true, "Actualizar (F5)", "refresh");
                        ui.add_space(8.0);
                        ui.vertical(|ui| {
                            ui.add_space(10.0);
                            ui.with_layout(Layout::top_down(Align::Max), |ui| {
                                ui.label(RichText::new(&name).strong().size(14.0));
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(&branch_label).size(12.0).color(c.text2));
                                    icons::show(ui, Icon::Branch, 12.0, c.muted);
                                });
                            });
                        });
                    });
                });
            });
        match action {
            Some("commit") => self.set_view(View::Changes),
            Some("pull") => self.open_pull(),
            Some("push") => self.open_push(None),
            Some("fetch") => self.open_fetch(None),
            Some("branch") => self.open_new_branch(None),
            Some("merge") => self.open_merge(),
            Some("stash") => self.dialogs.push(Dialog::stash()),
            Some("discard") => self.open_discard_all(),
            Some("undo") => self.open_undo(),
            Some("flow") => self.open_flow(),
            Some("pr") => self.open_create_pr(None),
            Some("terminal") => {
                if let Some(p) = self.active_path() {
                    crate::actions::open_terminal(&p);
                }
            }
            Some("folder") => {
                if let Some(p) = self.active_path() {
                    let _ = open::that(p);
                }
            }
            Some("settings") => self.dialogs.push(Dialog::settings(self)),
            Some("refresh") => self.refresh(true),
            _ => {}
        }
    }

    fn banner(&mut self, ctx: &egui::Context) {
        let c = theme::p();
        let Some(t) = self.tab() else { return };
        let Some(s) = &t.status else { return };
        let Some(state) = s.state else { return };
        let n = s.conflicted.len();
        let text = if n > 0 {
            format!("{} — {} conflictos. Resuélvelos y márcalos como resueltos.", state.label(), widgets::plural(n, "archivo tiene", "archivos tienen"))
        } else {
            format!("{} — no quedan conflictos, ya puedes continuar.", state.label())
        };
        let busy = self.busy.is_some();
        let mut act = None;
        egui::TopBottomPanel::top("banner").frame(egui::Frame::new().fill(c.yellow_soft).inner_margin(egui::Margin::symmetric(14, 8))).show(ctx, |ui| {
            ui.horizontal(|ui| {
                icons::show(ui, Icon::Alert, 18.0, c.yellow);
                ui.label(RichText::new(text).color(c.text));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let label = if state == RepoState::Merge { "Confirmar fusión" } else { "Continuar" };
                    if widgets::primary_button(ui, label, n == 0 && !busy).clicked() {
                        act = Some("continue");
                    }
                    if state == RepoState::Rebase && ui.button("Saltar commit").clicked() {
                        act = Some("skip");
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Abortar")).clicked() {
                        act = Some("abort");
                    }
                    if n > 0 && ui.button("Ver conflictos").clicked() {
                        act = Some("view");
                    }
                });
            });
        });
        match act {
            Some("continue") => self.continue_operation(state),
            Some("skip") => self.skip_rebase(),
            Some("abort") => self.abort_operation(state),
            Some("view") => self.set_view(View::Changes),
            _ => {}
        }
    }

    fn status_bar(&mut self, ctx: &egui::Context) {
        let c = theme::p();
        egui::TopBottomPanel::bottom("status").exact_height(26.0).frame(egui::Frame::new().fill(c.bg).inner_margin(egui::Margin::symmetric(12, 0))).show(ctx, |ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 14.0;
                let small = |t: String| RichText::new(t).size(12.0).color(c.text2);
                if let Some(t) = self.tab() {
                    if let Some(r) = &t.refs {
                        ui.horizontal(|ui| {
                            icons::show(ui, Icon::Branch, 12.0, c.muted);
                            ui.label(small(t.branch_label()));
                        });
                        if let Some(b) = r.current_local() {
                            ui.horizontal(|ui| {
                                icons::show(ui, Icon::Cloud, 13.0, c.muted);
                                match &b.upstream {
                                    Some(u) if b.gone => ui.label(small(format!("{u} (eliminada en el remoto)"))),
                                    Some(u) => ui.label(small(format!("{u} · ↑{} ↓{}", b.ahead, b.behind))),
                                    None => ui.label(small("Sin rama de seguimiento".into())),
                                };
                            });
                        }
                    }
                }
                if let Some(b) = &self.busy {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().size(12.0));
                        ui.label(small(format!("{b}…")));
                    });
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if let Some(t) = self.tab() {
                        ui.label(small(t.key.clone()));
                        if t.loaded {
                            let capped = t.commits.len() >= self.store.settings.max_commits;
                            let text = format!("{} commits{}", t.commits.len(), if capped { " (límite)" } else { "" });
                            let r = ui.label(small(text));
                            if capped {
                                r.on_hover_text("Límite configurable en Ajustes");
                            }
                        }
                    } else if let Some(v) = &self.git_version {
                        ui.label(small(v.clone()));
                    }
                });
            });
        });
    }

    /// Notices in a small modal in the centre. Clicking outside or Esc closes them, and so does
    /// "Cerrar" for warnings and errors, which don't close by themselves.
    fn toasts_ui(&mut self, ctx: &egui::Context) {
        if self.toasts.is_empty() || self.working.is_some() {
            return;
        }
        let c = theme::p();
        let sticky = self.toasts.iter().any(|t| t.until.is_none());
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::new("notice")).show(ctx, |ui| {
            ui.set_width(360.0);
            for (i, t) in self.toasts.iter().enumerate() {
                if i > 0 {
                    ui.add_space(8.0);
                }
                let (icon, color) = match t.kind {
                    ToastKind::Success => (Icon::Check, c.green),
                    ToastKind::Info => (Icon::Eye, c.accent),
                    ToastKind::Warn => (Icon::Alert, c.yellow),
                    ToastKind::Error => (Icon::Alert, c.red),
                };
                ui.horizontal_top(|ui| {
                    icons::show(ui, icon, 18.0, color);
                    ui.add_space(4.0);
                    ui.add(egui::Label::new(RichText::new(&t.text).size(14.0).color(c.text)).wrap());
                });
            }
            if sticky {
                ui.add_space(12.0);
                widgets::right_row(ui, |ui| {
                    if widgets::primary_button(ui, "Cerrar", true).clicked() {
                        close = true;
                    }
                });
            }
        });
        if close || modal.should_close() {
            self.toasts.clear();
        }
    }

    /// Spinner modal while a local operation runs (see [`Working`]).
    fn working_ui(&mut self, ctx: &egui::Context) {
        let Some(w) = &self.working else { return };
        let delay = Duration::from_millis(300);
        if !w.immediate && w.since.elapsed() < delay {
            ctx.request_repaint_after(delay - w.since.elapsed());
            return;
        }
        egui::Modal::new(egui::Id::new("working")).show(ctx, |ui| {
            ui.set_width(320.0);
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(20.0));
                ui.add_space(6.0);
                ui.add(egui::Label::new(RichText::new(&w.text).size(14.0)).wrap());
            });
        });
    }

    /// Network operation in progress: a plain-language description, a progress bar when git
    /// reports a percentage, and git's own output folded away under "Ver detalles técnicos".
    fn progress_ui(&mut self, ctx: &egui::Context) {
        let Some(p) = &mut self.progress else { return };
        let c = theme::p();
        let mut close = false;
        egui::Modal::new(egui::Id::new("progress")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.horizontal(|ui| {
                match &p.done {
                    None => {
                        ui.add(egui::Spinner::new().size(18.0));
                    }
                    Some(Ok(())) if p.notes.iter().any(|(k, _)| matches!(k, ToastKind::Warn | ToastKind::Error)) => {
                        icons::show(ui, Icon::Alert, 18.0, c.yellow);
                    }
                    Some(Ok(())) => {
                        icons::show(ui, Icon::Check, 18.0, c.green);
                    }
                    Some(Err(_)) => {
                        icons::show(ui, Icon::Alert, 18.0, c.red);
                    }
                }
                ui.heading(&p.title);
            });
            ui.add_space(8.0);
            match &p.done {
                None => {
                    ui.label(RichText::new(progress_message(&p.title)).color(c.text2));
                    ui.add_space(6.0);
                    match git_stage(&p.lines) {
                        Some((stage, Some(pct))) => {
                            ui.add(egui::ProgressBar::new(pct).text(format!("{stage}… {} %", (pct * 100.0).round())));
                        }
                        Some((stage, None)) => {
                            ui.label(widgets::small(format!("{stage}…")));
                        }
                        None => {
                            ui.label(widgets::small("Conectando con el servidor…"));
                        }
                    }
                }
                Some(Ok(())) if p.notes.is_empty() => {
                    ui.label("Completado.");
                }
                Some(Ok(())) => {
                    for (_, text) in &p.notes {
                        ui.add(egui::Label::new(text).wrap());
                    }
                }
                Some(Err(e)) => widgets::error_box(ui, e),
            }
            ui.add_space(8.0);
            // one id per operation: each starts folded
            let details = egui::CollapsingHeader::new(widgets::small("Ver detalles técnicos")).id_salt(("progress-log", p.started)).default_open(false).show(ui, |ui| {
                egui::Frame::new().fill(c.bg).corner_radius(6).inner_margin(8).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    egui::ScrollArea::vertical().max_height(180.0).stick_to_bottom(true).show(ui, |ui| {
                        if p.lines.is_empty() {
                            ui.label(widgets::small("Sin salida todavía."));
                        }
                        for l in p.lines.iter().rev().take(200).rev() {
                            ui.label(RichText::new(l).font(theme::mono(11.5)).color(c.text2));
                        }
                    });
                });
            });
            p.details = details.openness > 0.5;
            ui.add_space(8.0);
            widgets::right_row(ui, |ui| match &p.done {
                None => {
                    if ui.button("Cancelar").clicked() {
                        p.handle.cancel();
                    }
                    ui.label(widgets::small(format!("{} s", p.started.elapsed().as_secs())));
                    ctx.request_repaint_after(Duration::from_millis(500));
                }
                Some(_) => {
                    if widgets::primary_button(ui, "Cerrar", true).clicked() {
                        close = true;
                    }
                }
            });
        });
        if close {
            self.progress = None;
        }
    }
}

/// What a network operation does, in words for someone who doesn't know Git.
fn progress_message(title: &str) -> &'static str {
    let t = title.to_lowercase();
    if t.starts_with("pull") {
        "Descargando los cambios del servidor y añadiéndolos a tu rama."
    } else if t.starts_with("push") {
        "Enviando tus commits al servidor."
    } else if t.starts_with("fetch") {
        "Comprobando si hay novedades en el servidor."
    } else if t.starts_with("clonar") {
        "Descargando una copia del repositorio."
    } else if t.contains("submódulo") {
        "Descargando los submódulos del repositorio."
    } else if t.contains("lfs") {
        "Descargando los archivos grandes (LFS)."
    } else if t.contains("etiqueta") && t.starts_with("enviar") {
        "Enviando la etiqueta al servidor."
    } else {
        "Aplicando el cambio en el servidor."
    }
}

/// Current step of a git network command and its percentage, from the newest progress line
/// git printed ("Receiving objects:  45% (450/1000)") translated to plain words.
fn git_stage(lines: &[String]) -> Option<(&'static str, Option<f32>)> {
    lines.iter().rev().find_map(|line| {
        let line = line.trim().trim_start_matches("remote:").trim();
        let (phase, rest) = line.split_once(':')?;
        let stage = match phase.trim() {
            "Enumerating objects" | "Counting objects" => "Preparando",
            "Compressing objects" => "Comprimiendo",
            "Receiving objects" => "Descargando",
            "Writing objects" => "Subiendo",
            "Resolving deltas" => "Procesando",
            "Updating files" | "Checking out files" => "Actualizando archivos",
            "Filtering content" => "Descargando archivos grandes",
            _ => return None,
        };
        let pct = rest.split('%').next().and_then(|s| s.trim().parse::<f32>().ok()).filter(|_| rest.contains('%'));
        Some((stage, pct.map(|p| (p / 100.0).clamp(0.0, 1.0))))
    })
}

pub fn same_path(a: &str, b: &str) -> bool {
    if cfg!(target_os = "linux") {
        a == b
    } else {
        a.eq_ignore_ascii_case(b)
    }
}

fn separator(ui: &mut egui::Ui) {
    let c = theme::p();
    let (rect, _) = ui.allocate_exact_size(vec2(13.0, 36.0), Sense::hover());
    ui.painter().line_segment([rect.center_top(), rect.center_bottom()], Stroke::new(1.0_f32, c.border));
}

/// Toolbar button: icon over a label, with an optional count badge.
fn tool_button(ui: &mut egui::Ui, icon: Icon, label: &str, badge: Option<u32>, enabled: bool, tip: &str) -> egui::Response {
    let c = theme::p();
    let font = FontId::proportional(11.5);
    let w = ui.painter().layout_no_wrap(label.to_string(), font.clone(), c.text).size().x.max(30.0) + 16.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 52.0), if enabled { Sense::click() } else { Sense::hover() });
    if enabled && resp.hovered() {
        ui.painter().rect_filled(rect, 7.0, c.hover);
    }
    let color = if enabled { c.text2 } else { c.muted.gamma_multiply(0.55) };
    icons::paint(ui.painter(), Rect::from_center_size(pos2(rect.center().x, rect.min.y + 18.0), vec2(20.0, 20.0)), icon, if enabled && resp.hovered() { c.text } else { color });
    ui.painter().text(pos2(rect.center().x, rect.max.y - 11.0), Align2::CENTER_CENTER, label, font, color);
    if let Some(b) = badge {
        let text = b.to_string();
        let pos = pos2(rect.center().x + 13.0, rect.min.y + 8.0);
        let gw = ui.painter().layout_no_wrap(text.clone(), FontId::proportional(10.0), Color32::WHITE).size().x;
        let br = Rect::from_center_size(pos, vec2((gw + 8.0).max(16.0), 15.0));
        // black and white: the theme's text colour as the fill, its background for the digits
        ui.painter().rect_filled(br, 7.5, c.text);
        ui.painter().text(pos, Align2::CENTER_CENTER, text, FontId::proportional(10.0), c.bg);
    }
    resp.on_hover_text(tip)
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        for apply in self.bus.drain() {
            apply(self);
        }
        self.apply_theme(ctx);
        self.tick(ctx);
        self.update_tick(ctx);
        self.handle_shortcuts(ctx);
        self.tab_bar(ctx);
        if self.active.is_some() {
            self.toolbar(ctx);
            self.banner(ctx);
        }
        self.status_bar(ctx);
        let actions: Vec<(usize, String, crate::store::ActionScope)> =
            self.store.settings.custom_actions.iter().enumerate().map(|(i, a)| (i, a.name.clone(), a.scope)).collect();
        ctx.data_mut(|d| d.insert_temp(egui::Id::new("custom-actions"), actions));
        if self.active.is_some() {
            crate::views::sidebar::show(self, ctx);
            crate::views::central(self, ctx);
        } else {
            crate::views::home::show(self, ctx);
        }
        self.show_dialogs(ctx);
        self.progress_ui(ctx);
        self.working_ui(ctx);
        self.toasts_ui(ctx);
        // remember the window geometry
        let (rect, maximized) = ctx.input(|i| (i.viewport().inner_rect, i.viewport().maximized.unwrap_or(false)));
        if let Some(r) = rect {
            let w = [r.min.x, r.min.y, r.width(), r.height()];
            if !maximized && self.store.settings.window != Some(w) {
                self.store.settings.window = Some(w);
            }
        }
        self.store.settings.maximized = maximized;
    }

    fn save(&mut self, _storage: &mut dyn eframe::Storage) {
        self.save_now();
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_now();
    }
}

//! Modal dialogs. Only the top dialog is shown; a dialog can push another on top of itself
//! (for example a confirmation) and stays underneath until that one closes.

use std::path::PathBuf;

use codesprout_core::browser::{self, Browsers};
use codesprout_core::credentials::{self, Provider};
use codesprout_core::flow::{self, FinishOptions, FlowConfig, FlowKind, PendingChanges};
use codesprout_core::hosting::{self, HostedRepo, RemoteRef};
use codesprout_core::rebase::{self, TodoAction, TodoEntry};
use codesprout_core::repo::{self as git, PushArgs};
use codesprout_core::history::{self, Undo, UndoKind};
use codesprout_core::{extras, Commit, OpHandle, ResetMode};
use eframe::egui::{self, Align, Key, Layout, RichText};

use crate::actions::{find_remote_ref, pick_folder};
use crate::app::{App, ToastKind};
use crate::repo_state::RepoTab;
use crate::store::{ActionScope, CustomAction, ThemePref};
use crate::theme;
use crate::widgets::{self, field_label, text_field};

type Action = Box<dyn FnOnce(&mut App)>;
type PendingAction = Box<dyn FnOnce(&mut App, PendingChanges)>;

pub struct SettingsState {
    theme: ThemePref,
    max_commits: String,
    auto_fetch: u32,
    word_diff: bool,
    sign_commits: bool,
    check_updates: bool,
    rerere: bool,
    name: String,
    email: String,
    global: bool,
    diff_tool: String,
    merge_tool: String,
    actions: Vec<CustomAction>,
    repo: Option<PathBuf>,
    original: (String, String, String, String),
    original_rerere: bool,
}

pub struct RebaseRow {
    commit: Commit,
    action: usize,
    message: String,
}

/// A local branch in the pull dialog: `branch` is the remote branch it is updated from ("" = none on that remote).
pub struct PullRow {
    local: String,
    current: bool,
    behind: u32,
    branch: String,
    on: bool,
}

/// What a push does with the upstream of a branch.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Track {
    /// Leave it as it is.
    Keep,
    /// Follow the remote branch it is pushed to.
    On,
    /// Follow none.
    Off,
}

/// A local branch in the push dialog.
pub struct PushRow {
    local: String,
    ahead: u32,
    published: bool,
    remote_branch: String,
    /// Its upstream now (`remote/branch`), on any remote.
    upstream: Option<String>,
    track: Track,
    on: bool,
}

impl PushRow {
    /// A branch that is not on the remote yet will follow the one it creates; the others keep
    /// what they have.
    fn new(b: &codesprout_core::LocalBranch, remote: &str, refs: &codesprout_core::Refs, on: bool) -> Self {
        let remote_branch = b.tracked_on(remote).unwrap_or(&b.name).to_string();
        let published = b.upstream.is_some() && !b.gone || refs.remote.iter().any(|r| r.remote == remote && r.branch == remote_branch);
        let track = if published { Track::Keep } else { Track::On };
        PushRow { local: b.name.clone(), ahead: b.ahead, published, remote_branch, upstream: b.upstream.clone(), track, on }
    }

    /// Checkbox with three states: checked (on), empty (off) and filled (keep).
    fn track_check(&mut self, ui: &mut egui::Ui, remote: &str) {
        let keep = self.track == Track::Keep;
        let mut checked = self.track == Track::On;
        let r = ui.add(egui::Checkbox::without_text(&mut checked).indeterminate(keep));
        if keep {
            let (icon, _) = ui.spacing().icon_rectangles(r.rect);
            ui.painter().rect_filled(icon, 2.0, ui.style().interact(&r).fg_stroke.color);
        }
        if r.clicked() {
            self.track = match self.track {
                Track::Keep => Track::On,
                Track::On => Track::Off,
                Track::Off => Track::Keep,
            };
        }
        let now = self.upstream.as_ref().map_or("no sigue a ninguna rama remota".to_string(), |u| format!("sigue a {u}"));
        r.on_hover_text(match self.track {
            Track::Keep => format!("Mantener el seguimiento como está: ahora {now}."),
            Track::On => format!("Activar el seguimiento: la rama seguirá a {remote}/{}.", self.remote_branch.trim()),
            Track::Off => "Desactivar el seguimiento: la rama no seguirá a ninguna rama remota.".into(),
        });
    }
}

/// Remote branch a local branch pulls from on `remote`: its upstream there, else one with the same name.
fn pull_source(b: &codesprout_core::LocalBranch, remote: &str, branches: &[(String, String)]) -> String {
    match &b.upstream_branch {
        Some(u) if b.upstream_remote.as_deref() == Some(remote) && !b.gone => u.clone(),
        _ if branches.iter().any(|(r, br)| r == remote && br == &b.name) => b.name.clone(),
        _ => String::new(),
    }
}

const REBASE_ACTIONS: [&str; 6] = ["Mantener", "Cambiar mensaje", "Combinar (squash)", "Combinar sin mensaje (fixup)", "Parar para editar", "Eliminar"];

pub enum Dialog {
    Error { title: String, msg: String },
    IdentityNeeded { msg: String, name: String, email: String, global: bool, error: Option<String> },
    Confirm { title: String, msg: String, detail: Option<String>, label: String, danger: bool, action: Option<Action> },
    /// Uncommitted changes before an operation (see [`App::with_pending`]). With `carry_to` they
    /// can be taken there or stashed; without it they can only be stashed first.
    Pending { title: String, count: usize, carry_to: Option<String>, choice: PendingChanges, action: Option<PendingAction> },
    Output { title: String, text: String },
    Stash { msg: String, untracked: bool, keep_index: bool },
    Settings(Box<SettingsState>),
    /// `pending`: what the user has to do to finish signing in, and how to cancel it.
    /// `browser`: position in `browsers` of the one to sign in with; `None` is the default one.
    Accounts { host: String, provider: Provider, pending: Option<(String, OpHandle)>, error: Option<String>, gcm: Option<bool>, browsers: Option<Browsers>, browser: Option<usize> },
    CheckoutRemote { remote_ref: String, name: String, exists: bool, error: Option<String> },
    /// Created from HEAD, or from the commit in `picker` if `from_commit`.
    NewBranch { name: String, from_commit: bool, picker: CommitPicker, checkout: bool, error: Option<String> },
    RenameBranch { old: String, new: String, error: Option<String> },
    DeleteBranch { name: String, force: bool, remote_too: bool, upstream: Option<(String, String, String)> },
    Merge { options: Vec<String>, target: String, fixed: Option<String>, no_ff: bool },
    CherryPick { hash: String, subject: String, onto: String, is_merge: bool, no_commit: bool },
    Reset { hash: String, label: String, mode: ResetMode },
    Tag { hash: String, name: String, msg: String, push: bool, remote: String, remotes: Vec<String>, sign: bool, error: Option<String> },
    DeleteTag { name: String, remote: Option<String>, remote_too: bool },
    DiscardAll { tracked: usize, untracked: usize, with_untracked: bool },
    Fetch { remote: Option<String>, delete_gone: bool },
    Pull { remotes: Vec<String>, remote: String, branches: Vec<(String, String)>, rows: Vec<PullRow>, rebase: bool, error: Option<String> },
    Push { remotes: Vec<String>, remote: String, rows: Vec<PushRow>, tags: bool, force: bool, error: Option<String> },
    AddRemote { name: String, url: String, error: Option<String> },
    EditRemote { name: String, new_name: String, url: String, old_url: String, error: Option<String> },
    Clone { url: String, parent: String, name: String, touched: bool, provider: Option<Provider>, repos: Option<Vec<HostedRepo>>, loading: bool, filter: String, use_ssh: bool, error: Option<String> },
    InteractiveRebase { base: Option<String>, base_label: String, rows: Option<Vec<RebaseRow>>, has_merges: bool, error: Option<String> },
    FlowInit { cfg: FlowConfig, branches: Vec<String>, error: Option<String> },
    /// `current` is the feature/release/hotfix checked out (without prefix): then only finishing it is offered.
    /// If there are uncommitted changes, `pending` says where they go when starting.
    Flow { cfg: FlowConfig, kind: FlowKind, current: Option<String>, name: String, keep: bool, tag_msg: String, pending: PendingChanges, error: Option<String> },
    CreatePr { remote: Option<RemoteRef>, title: String, body: String, source: String, target: String, locals: Vec<String>, targets: Vec<String>, draft: bool, error: Option<String> },
    LfsTrack { pattern: String, error: Option<String> },
    SubmoduleAdd { url: String, path: String, error: Option<String> },
    WorktreeAdd { path: String, branch: String, new_branch: bool, error: Option<String> },
    Update { error: Option<String> },
}

enum Out {
    Keep,
    Close,
}

impl Dialog {
    pub fn error(title: &str, msg: &str) -> Self {
        Dialog::Error { title: title.into(), msg: msg.into() }
    }
    pub fn output(title: &str, text: &str) -> Self {
        Dialog::Output { title: title.into(), text: text.into() }
    }
    pub fn identity_needed(msg: &str) -> Self {
        Dialog::IdentityNeeded { msg: msg.into(), name: String::new(), email: String::new(), global: true, error: None }
    }
    pub fn update() -> Self {
        Dialog::Update { error: None }
    }
    pub fn stash() -> Self {
        Dialog::Stash { msg: String::new(), untracked: true, keep_index: false }
    }
    pub fn accounts() -> Self {
        Dialog::Accounts { host: "github.com".into(), provider: Provider::GitHub, pending: None, error: None, gcm: None, browsers: None, browser: None }
    }
    pub fn pending(title: &str, count: usize, carry_to: Option<String>, action: PendingAction) -> Self {
        Dialog::Pending { title: title.into(), count, carry_to, choice: PendingChanges::Carry, action: Some(action) }
    }
    pub fn checkout_remote(remote_ref: String, name: String, exists: bool) -> Self {
        Dialog::CheckoutRemote { remote_ref, name, exists, error: None }
    }
    pub fn settings(app: &App) -> Self {
        let s = &app.store.settings;
        let repo = app.active_path();
        let (name, email, global, diff_tool, merge_tool, rerere) = match &repo {
            Some(p) => {
                let id = git::identity(p);
                let global = !id.name.is_empty() && id.name == id.global_name;
                let rerere = git::config_value(p, "rerere.enabled") == "true";
                (id.name, id.email, global, git::config_value(p, "diff.tool"), git::config_value(p, "merge.tool"), rerere)
            }
            None => (String::new(), String::new(), true, String::new(), String::new(), false),
        };
        Dialog::Settings(Box::new(SettingsState {
            theme: s.theme,
            max_commits: s.max_commits.to_string(),
            auto_fetch: s.auto_fetch_min,
            word_diff: s.word_diff,
            sign_commits: s.sign_commits,
            check_updates: s.check_updates,
            rerere,
            original_rerere: rerere,
            original: (name.clone(), email.clone(), diff_tool.clone(), merge_tool.clone()),
            name,
            email,
            global,
            diff_tool,
            merge_tool,
            actions: s.custom_actions.clone(),
            repo,
        }))
    }
}

fn err(ui: &mut egui::Ui, e: &Option<String>) {
    if let Some(e) = e {
        ui.add_space(4.0);
        widgets::error_box(ui, e);
    }
}

/// Right-aligned button row. Returns (cancel, primary) clicks.
fn buttons(ui: &mut egui::Ui, primary: &str, danger: bool, enabled: bool) -> (bool, bool) {
    ui.add_space(10.0);
    let mut res = (false, false);
    widgets::right_row(ui, |ui| {
        let ok = if danger { widgets::danger_button(ui, primary, enabled) } else { widgets::primary_button(ui, primary, enabled) };
        res.1 = ok.clicked();
        res.0 = ui.button("Cancelar").clicked();
    });
    res
}

fn check(ui: &mut egui::Ui, v: &mut bool, text: &str) {
    ui.checkbox(v, text);
}

/// List of the loaded commits, with a filter, to choose one.
pub struct CommitPicker {
    hash: Option<String>,
    filter: String,
    /// Scroll to the chosen commit the next time the list is drawn.
    reveal: bool,
}

impl CommitPicker {
    fn filter_id() -> egui::Id {
        egui::Id::new("commit-picker-filter")
    }

    /// Returns whether Enter was pressed in the filter, which chooses the first match.
    fn show(&mut self, ui: &mut egui::Ui, t: &RepoTab) -> bool {
        const ROW: f32 = 44.0;
        const VISIBLE: f32 = 5.0;
        let field = ui.add(
            egui::TextEdit::singleline(&mut self.filter)
                .id(Self::filter_id())
                .hint_text("Filtrar por mensaje, autor, rama, etiqueta o hash")
                .desired_width(f32::INFINITY),
        );
        self.reveal |= field.changed();
        let q = self.filter.trim().to_lowercase();
        let found: Vec<&Commit> = t.commits.iter().filter(|c| q.is_empty() || crate::views::history::matches(t, c, &q)).collect();
        // a commit older than the ones loaded, or of a branch that is not shown
        let typed = (found.is_empty() && (4..=64).contains(&q.len()) && q.bytes().all(|b| b.is_ascii_hexdigit())).then(|| q.clone());
        let enter = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        if enter && !q.is_empty() {
            if let Some(h) = found.first().map(|c| c.hash.clone()).or_else(|| typed.clone()) {
                self.hash = Some(h);
            }
        }
        egui::Frame::new().fill(theme::p().bg).corner_radius(6).inner_margin(4).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let mut area = egui::ScrollArea::vertical().id_salt("commit-picker").max_height(ROW * VISIBLE).min_scrolled_height(ROW * VISIBLE).auto_shrink([false, false]);
            if std::mem::take(&mut self.reveal) {
                let i = found.iter().position(|c| Some(&c.hash) == self.hash.as_ref()).unwrap_or(0);
                area = area.vertical_scroll_offset(i.saturating_sub(2) as f32 * ROW);
            }
            area.show_rows(ui, ROW, found.len().max(1), |ui, range| {
                if found.is_empty() {
                    match typed {
                        Some(h) => {
                            let chosen = self.hash.as_ref() == Some(&h);
                            let text = format!("Usar {h} (no está en el historial cargado)");
                            if widgets::row(ui, chosen, ROW, |ui| _ = ui.add(egui::Label::new(text).selectable(false))).clicked() {
                                self.hash = Some(h);
                            }
                        }
                        None => _ = ui.label(widgets::muted("Ningún commit coincide.")),
                    }
                    return;
                }
                for c in &found[range] {
                    let chosen = self.hash.as_ref() == Some(&c.hash);
                    let resp = widgets::row(ui, chosen, ROW, |ui| {
                        // two lines: long branch names must not leave the subject without room
                        ui.vertical(|ui| {
                            ui.add_space(3.0);
                            ui.add(egui::Label::new(&c.subject).selectable(false).truncate());
                            ui.horizontal(|ui| {
                                let info = format!("{} · {} · {}", &c.hash[..8], widgets::short_date(c.time), c.author);
                                ui.add(egui::Label::new(widgets::small(info)).selectable(false));
                                crate::views::history::ref_badges(ui, t.ref_map.get(&c.hash));
                            });
                        });
                    });
                    if resp.on_hover_text(format!("{}\n{} · {}", c.subject, c.author, widgets::full_time(c.time))).clicked() {
                        self.hash = Some(c.hash.clone());
                    }
                }
            });
        });
        // the filter or the scroll can hide the chosen commit: always say which one it is
        let chosen = match &self.hash {
            Some(h) => format!("Elegido: {} · {}", &h[..8.min(h.len())], t.commit(h).map_or("no está en el historial cargado", |c| &c.subject)),
            None => "Elige un commit de la lista.".into(),
        };
        ui.add(egui::Label::new(widgets::small(chosen)).truncate());
        enter
    }
}

/// Text field for a branch name that turns what is typed into a valid name on the fly.
fn branch_name_field(ui: &mut egui::Ui, name: &mut String, hint: &str) -> egui::Response {
    let r = text_field(ui, name, hint);
    if r.changed() {
        *name = git::branch_name_input(name);
    }
    r
}

/// Puts the keyboard in the main text field of a dialog when it opens, so the user can type right
/// away. From then on the focus is the user's: it is not taken back.
#[derive(Default)]
pub struct FieldFocus {
    /// The dialog on top, by the id of its modal.
    dialog: Option<egui::Id>,
    /// Its field has not got the focus yet. Asking once is not enough: egui takes the focus away
    /// from a field while it measures a new modal and while there is another one (a notice) above.
    pending: bool,
}

impl FieldFocus {
    fn opened(&mut self, dialog: egui::Id) {
        if self.dialog != Some(dialog) {
            *self = FieldFocus { dialog: Some(dialog), pending: true };
        }
    }

    fn closed(&mut self) {
        *self = FieldFocus::default();
    }

    /// To be called on every frame with the field that has to be filled in.
    fn give(&mut self, field: &egui::Response) {
        if self.pending {
            if field.has_focus() {
                self.pending = false;
            } else {
                field.request_focus();
                // a notice can go away by itself, with no input that makes egui draw again; not on
                // every frame, because it can also stay there until the user closes it
                field.ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
    }
}

impl App {
    /// Asks before running `action`, which is about the repository that is active now: if it is
    /// another one when the user accepts, nothing is done.
    pub fn confirm(&mut self, title: &str, msg: &str, detail: Option<String>, label: &str, danger: bool, action: impl FnOnce(&mut App) + 'static) {
        let asked = self.active_key();
        let action = move |app: &mut App| {
            if app.active_key() == asked {
                action(app);
            } else {
                app.toast("Has cambiado de repositorio con el diálogo abierto, así que no se ha hecho nada.", ToastKind::Warn);
            }
        };
        self.dialogs.push(Dialog::Confirm { title: title.into(), msg: msg.into(), detail, label: label.into(), danger, action: Some(Box::new(action)) });
    }

    pub fn show_dialogs(&mut self, ctx: &egui::Context) {
        let Some(mut d) = self.dialogs.pop() else { return };
        let below = self.dialogs.len();
        let esc = ctx.input(|i| i.key_pressed(Key::Escape));
        let mut out = Out::Keep;
        let width = match &d {
            Dialog::Push { .. } => 720.0,
            Dialog::Settings(_) | Dialog::InteractiveRebase { .. } | Dialog::Clone { .. } | Dialog::NewBranch { .. } => 640.0,
            Dialog::CreatePr { .. } | Dialog::Output { .. } | Dialog::Accounts { .. } | Dialog::Update { .. } => 560.0,
            _ => 460.0,
        };
        // Each kind of dialog gets its own id: egui remembers a modal's size, and a small dialog
        // must not open with the size of a big one shown before it.
        let id = egui::Id::new(("dialog", below, std::mem::discriminant(&d)));
        self.field_focus.opened(id);
        // A dialog taller than the window scrolls instead of going off screen
        let max_height = (ctx.screen_rect().height() - 120.0).max(200.0);
        egui::Modal::new(id).frame(egui::Frame::popup(&ctx.style()).inner_margin(20)).show(ctx, |ui| {
            ui.set_width(width);
            // the modal's max rect is last frame's size; widen it so the scroll area can grow
            ui.set_max_height(max_height);
            egui::ScrollArea::vertical().id_salt("dialog-scroll").max_height(max_height).show(ui, |ui| {
                ui.set_width(width);
                ui.spacing_mut().item_spacing.y = 8.0;
                out = self.dialog_body(ui, &mut d);
            });
        });
        if esc && !matches!(d, Dialog::Accounts { pending: Some(_), .. }) && !(matches!(d, Dialog::Update { .. }) && self.update.installing.is_some()) {
            out = Out::Close;
        }
        match out {
            Out::Keep => self.dialogs.insert(below, d),
            Out::Close => self.field_focus.closed(),
        }
    }

    fn dialog_body(&mut self, ui: &mut egui::Ui, d: &mut Dialog) -> Out {
        let busy = self.busy.is_some();
        let path = self.active_path();
        match d {
            Dialog::Error { title, msg } => {
                ui.heading(title.as_str());
                widgets::error_box(ui, msg);
                ui.add_space(8.0);
                let mut close = false;
                widgets::right_row(ui, |ui| {
                    if ui.button("Copiar").clicked() {
                        ui.ctx().copy_text(msg.clone());
                    }
                    close = widgets::primary_button(ui, "Aceptar", true).clicked();
                });
                if close {
                    return Out::Close;
                }
            }
            Dialog::Output { title, text } => {
                ui.heading(title.as_str());
                egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                    ui.add(egui::TextEdit::multiline(&mut text.as_str()).font(theme::mono(12.0)).desired_width(f32::INFINITY));
                });
                if widgets::primary_button(ui, "Cerrar", true).clicked() {
                    return Out::Close;
                }
            }
            Dialog::IdentityNeeded { msg, name, email, global, error } => {
                ui.heading("Identidad de Git");
                widgets::error_box(ui, msg);
                ui.label("Git necesita tu nombre y tu email para firmar los commits.");
                field_label(ui, "Nombre");
                self.field_focus.give(&text_field(ui, name, "Tu nombre"));
                field_label(ui, "Email");
                text_field(ui, email, "tu@email.com");
                check(ui, global, "Usar en todos los repositorios (global)");
                err(ui, error);
                let (cancel, ok) = buttons(ui, "Guardar", false, true);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    if name.trim().is_empty() || email.trim().is_empty() {
                        *error = Some("Nombre y email son obligatorios.".into());
                    } else if let Some(p) = &path {
                        match git::set_identity(p, name, email, *global) {
                            Ok(()) => {
                                self.ok("Identidad guardada");
                                return Out::Close;
                            }
                            Err(e) => *error = Some(e.to_string()),
                        }
                    }
                }
            }
            Dialog::Confirm { title, msg, detail, label, danger, action } => {
                ui.heading(title.as_str());
                ui.label(msg.as_str());
                if let Some(dt) = detail {
                    ui.label(widgets::small(dt.as_str()));
                }
                let (cancel, ok) = buttons(ui, label, *danger, true);
                if cancel {
                    return Out::Close;
                }
                if ok || ui.input(|i| i.key_pressed(Key::Enter)) {
                    if let Some(a) = action.take() {
                        a(self);
                    }
                    return Out::Close;
                }
            }
            Dialog::Pending { title, count, carry_to, choice, action } => {
                ui.heading(title.as_str());
                let n = widgets::plural(*count, "archivo con cambios sin confirmar", "archivos con cambios sin confirmar");
                match carry_to {
                    Some(dest) => {
                        ui.label(format!("Tienes {n}. ¿Qué hago con ellos?"));
                        ui.radio_value(choice, PendingChanges::Carry, format!("Llevarlos a {dest}"));
                        ui.radio_value(choice, PendingChanges::Stash, "Guardarlos en un stash");
                    }
                    None => {
                        ui.label(format!("Tienes {n}. Si la operación se complica (conflictos, abortarla…) podrías perderlos."));
                        ui.label(widgets::small("Se guardarán antes en un stash y podrás recuperarlos desde la lista de stashes."));
                    }
                }
                let label = if carry_to.is_some() { "Continuar" } else { "Guardar en stash y continuar" };
                let (cancel, ok) = buttons(ui, label, false, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    let c = if carry_to.is_some() { *choice } else { PendingChanges::Stash };
                    if let Some(a) = action.take() {
                        a(self, c);
                    }
                    return Out::Close;
                }
            }
            Dialog::CherryPick { hash, subject, onto, is_merge, no_commit } => {
                ui.heading("Cherry-pick");
                ui.label(format!("Aplicar «{subject}» ({}) sobre {onto}.", &hash[..8.min(hash.len())]));
                check(ui, no_commit, "No hacer commit todavía (--no-commit)");
                if *no_commit {
                    ui.label(widgets::small("Los cambios quedarán preparados en «Cambios», junto a los que ya tengas, para revisarlos y confirmarlos tú."));
                }
                let (cancel, ok) = buttons(ui, "Cherry-pick", false, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok || !busy && ui.input(|i| i.key_pressed(Key::Enter)) {
                    self.do_cherry_pick(hash.clone(), *is_merge, *no_commit);
                    return Out::Close;
                }
            }
            Dialog::Stash { msg, untracked, keep_index } => {
                ui.heading("Guardar cambios en stash");
                ui.label("Guarda temporalmente tus cambios y deja el directorio de trabajo limpio.");
                field_label(ui, "Mensaje");
                self.field_focus.give(&text_field(ui, msg, "Descripción (opcional)"));
                check(ui, untracked, "Incluir archivos sin seguimiento");
                check(ui, keep_index, "Mantener los cambios preparados en el índice");
                let (cancel, ok) = buttons(ui, "Guardar stash", false, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    let (Some(p), m, u, k) = (path, msg.trim().to_string(), *untracked, *keep_index) else { return Out::Close };
                    self.op("Stash", move || git::stash_save(&p, &m, u, k), |app, _| app.ok("Cambios guardados en stash"));
                    return Out::Close;
                }
            }
            Dialog::CheckoutRemote { remote_ref, name, exists, error } => {
                ui.heading("Crear rama local");
                ui.label(format!("Se creará una rama local que sigue a {remote_ref} y se cambiará a ella."));
                if *exists {
                    ui.label(widgets::small("Ya existe una rama local con ese nombre que no sigue a esta rama remota."));
                }
                field_label(ui, "Nombre de la rama local");
                self.field_focus.give(&branch_name_field(ui, name, ""));
                err(ui, error);
                let (cancel, ok) = buttons(ui, "Crear y cambiar", false, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    let (r, n) = (remote_ref.clone(), git::branch_name(name));
                    if self.blocked_by_operation() {
                        return Out::Close;
                    }
                    self.with_pending("Crear rama local", Some(n.clone()), move |app, pending| {
                        let Some(p) = app.active_path() else { return };
                        let text = format!("Creando la rama {n} y cambiando a ella…");
                        let pc = pending.unwrap_or_default();
                        let dest = n.clone();
                        app.op_shown("Checkout", text, move || git::switch_with(&p, pc, &dest, || git::checkout_remote(&p, &r, &dest)), move |app, res| {
                            app.switch_done(&res, pending, format!("Rama {n} creada"));
                        });
                    });
                    return Out::Close;
                }
            }
            Dialog::NewBranch { name, from_commit, picker, checkout, error } => {
                ui.heading("Nueva rama");
                field_label(ui, "Nombre");
                let name_field = branch_name_field(ui, name, "feature/mi_rama");
                if !ui.memory(|m| m.has_focus(CommitPicker::filter_id())) {
                    name_field.request_focus();
                }
                field_label(ui, "Crear desde");
                let mut picked_with_enter = false;
                if let Some(t) = self.tab() {
                    let detached = t.refs.as_ref().is_some_and(|r| r.current_branch.is_none());
                    let head = if detached { t.branch_label() } else { format!("La rama activa: {} (HEAD)", t.branch_label()) };
                    ui.radio_value(from_commit, false, head);
                    ui.radio_value(from_commit, true, "Un commit concreto");
                    if *from_commit {
                        picked_with_enter = picker.show(ui, t);
                    }
                }
                check(ui, checkout, "Cambiar a la nueva rama");
                err(ui, error);
                let (cancel, ok) = buttons(ui, "Crear rama", false, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok || (!picked_with_enter && ui.input(|i| i.key_pressed(Key::Enter))) {
                    let n = git::branch_name(name);
                    let refs = self.tab().and_then(|t| t.refs.as_ref());
                    let exists = refs.is_some_and(|r| r.local.iter().any(|b| b.name == n));
                    let start = picker.hash.clone().filter(|_| *from_commit);
                    let at_head = start.is_none() || start == refs.and_then(|r| r.head.clone());
                    if n.is_empty() {
                        *error = Some("Escribe un nombre para la rama.".into());
                    } else if exists {
                        *error = Some(format!("Ya existe una rama llamada «{n}»."));
                    } else if *from_commit && start.is_none() {
                        *error = Some("Elige el commit desde el que crear la rama.".into());
                    } else if let Some(p) = path {
                        let (s, co) = (start, *checkout);
                        let label = n.clone();
                        if !co {
                            self.op("Crear rama", move || git::create_branch(&p, &n, s.as_deref(), false), move |app, _| app.ok(format!("Rama {label} creada")));
                            return Out::Close;
                        }
                        if self.blocked_by_operation() {
                            return Out::Close;
                        }
                        // from the current commit the changes simply stay; from elsewhere, ask
                        let ask = if at_head { None } else { Some(n.clone()) };
                        let run = move |app: &mut App, pending: Option<PendingChanges>| {
                            let pc = pending.unwrap_or_default();
                            app.op("Crear rama", move || git::switch_with(&p, pc, &n, || git::create_branch(&p, &n, s.as_deref(), true)), move |app, r| {
                                app.switch_done(&r, pending, format!("Rama {label} creada"));
                            });
                        };
                        match ask {
                            Some(dest) => self.with_pending("Nueva rama", Some(dest), run),
                            None => run(self, None),
                        }
                        return Out::Close;
                    }
                }
            }
            Dialog::RenameBranch { old, new, error } => {
                ui.heading("Renombrar rama");
                field_label(ui, "Nuevo nombre");
                self.field_focus.give(&branch_name_field(ui, new, ""));
                err(ui, error);
                let (cancel, ok) = buttons(ui, "Renombrar", false, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    let n = git::branch_name(new);
                    if n.is_empty() || &n == old {
                        *error = Some("Escribe un nombre distinto.".into());
                    } else if let Some(p) = path {
                        let o = old.clone();
                        self.op("Renombrar rama", move || git::rename_branch(&p, &o, &n), |_, _| {});
                        return Out::Close;
                    }
                }
            }
            Dialog::DeleteBranch { name, force, remote_too, upstream } => {
                ui.heading("Eliminar rama");
                ui.label(format!("¿Eliminar la rama local {name}?"));
                check(ui, force, "Forzar aunque tenga commits sin fusionar");
                if *force {
                    ui.label(widgets::small("Sus commits que no estén en otra rama dejarán de verse. Al terminar te diré su hash para recuperarlos si hace falta."));
                }
                if let Some((_, _, label)) = upstream {
                    check(ui, remote_too, &format!("Eliminar también {label} en el remoto"));
                }
                let (cancel, ok) = buttons(ui, "Eliminar", true, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    let Some(p) = path else { return Out::Close };
                    let (n, f) = (name.clone(), *force);
                    let remote = if *remote_too { upstream.clone() } else { None };
                    let label = n.clone();
                    self.op("Eliminar rama", move || git::delete_branch(&p, &n, f), move |app, d| {
                        if d.unmerged > 0 {
                            let short = &d.hash[..8.min(d.hash.len())];
                            let msg = format!(
                                "Rama {label} eliminada. Tenía {} sin fusionar en ninguna otra rama: puedes recuperarla creando una rama en {short}.",
                                crate::widgets::plural(d.unmerged, "commit", "commits")
                            );
                            app.dialogs.push(Dialog::output("Rama eliminada", &format!("{msg}\n\nHash completo: {}", d.hash)));
                        } else {
                            app.ok(format!("Rama {label} eliminada"));
                        }
                        if let Some((r, b, _)) = remote {
                            app.delete_remote_branch(r, b);
                        }
                    });
                    return Out::Close;
                }
            }
            Dialog::Merge { options, target, fixed, no_ff } => {
                let cur = self.tab().map(|t| t.branch_label()).unwrap_or_default();
                ui.heading("Merge");
                match fixed {
                    Some(l) => {
                        ui.label(format!("Fusionar {l} en {cur}."));
                    }
                    None => {
                        ui.label(format!("Fusionar una rama en {cur}."));
                        field_label(ui, "Rama a fusionar");
                        widgets::combo(ui, "merge-target", target, options);
                    }
                }
                check(ui, no_ff, "Crear siempre un commit de fusión (--no-ff)");
                if self.tab().is_some_and(|t| t.change_count() > 0) {
                    ui.label(widgets::small("Tus cambios sin confirmar se apartan durante la fusión y vuelven al terminar (o al abortarla)."));
                }
                let (cancel, ok) = buttons(ui, "Fusionar", false, !busy && !target.is_empty());
                if cancel {
                    return Out::Close;
                }
                if ok {
                    let (Some(p), t, nf) = (path, target.clone(), *no_ff) else { return Out::Close };
                    self.op("Merge", move || git::merge(&p, &t, nf), |app, r| {
                        if !app.handle_conflicts(&r, "La fusión") {
                            app.ok("Fusión completada");
                        }
                    });
                    return Out::Close;
                }
            }
            Dialog::Reset { hash, label, mode } => {
                let cur = self.tab().map(|t| t.branch_label()).unwrap_or_default();
                ui.heading("Reset");
                ui.label(format!("Mover {cur} a {label}."));
                for (m, t, desc) in [
                    (ResetMode::Soft, "Soft", "Mueve la rama; los cambios quedan preparados."),
                    (ResetMode::Mixed, "Mixed (recomendado)", "Mueve la rama; los cambios quedan en el directorio de trabajo sin preparar."),
                    (ResetMode::Hard, "Hard", "Mueve la rama y DESCARTA todos los cambios. Antes se guarda una copia en la lista de stashes."),
                ] {
                    ui.radio_value(mode, m, RichText::new(t).strong());
                    ui.label(widgets::small(format!("      {desc}")));
                }
                let (cancel, ok) = buttons(ui, "Reset", true, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    self.do_reset(hash.clone(), *mode);
                    return Out::Close;
                }
            }
            Dialog::Tag { hash, name, msg, push, remote, remotes, sign, error } => {
                ui.heading("Nueva etiqueta");
                field_label(ui, "Nombre");
                self.field_focus.give(&text_field(ui, name, "v1.0.0"));
                ui.label(widgets::small(format!("En el commit {}", &hash[..8.min(hash.len())])));
                field_label(ui, "Mensaje");
                ui.add(egui::TextEdit::multiline(msg).hint_text("Opcional: si escribes un mensaje se crea una etiqueta anotada").desired_rows(3).desired_width(f32::INFINITY));
                check(ui, sign, "Firmar la etiqueta (GPG/SSH)");
                if !remotes.is_empty() {
                    ui.horizontal(|ui| {
                        check(ui, push, "Enviar al remoto");
                        widgets::combo(ui, "tag-remote", remote, remotes);
                    });
                }
                err(ui, error);
                let (cancel, ok) = buttons(ui, "Crear etiqueta", false, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    let n = name.trim().to_string();
                    let exists = self.tab().and_then(|t| t.refs.as_ref()).is_some_and(|r| r.tags.iter().any(|t| t.name == n));
                    if n.is_empty() {
                        *error = Some("Escribe un nombre.".into());
                    } else if exists {
                        *error = Some(format!("Ya existe la etiqueta «{n}»."));
                    } else if let Some(p) = path {
                        let (h, m, s) = (hash.clone(), msg.trim().to_string(), *sign);
                        let pushto = push.then(|| remote.clone());
                        let nn = n.clone();
                        self.op("Crear etiqueta", move || git::create_tag(&p, &n, Some(&h), &m, s), move |app, _| match pushto {
                            Some(r) => app.push_tag(r, nn),
                            None => app.ok("Etiqueta creada"),
                        });
                        return Out::Close;
                    }
                }
            }
            Dialog::DeleteTag { name, remote, remote_too } => {
                ui.heading("Eliminar etiqueta");
                ui.label(format!("¿Eliminar la etiqueta {name}?"));
                if let Some(r) = remote {
                    check(ui, remote_too, &format!("Eliminarla también de {r}"));
                }
                let (cancel, ok) = buttons(ui, "Eliminar", true, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    let Some(p) = path else { return Out::Close };
                    let n = name.clone();
                    let rem = if *remote_too { remote.clone() } else { None };
                    let nn = n.clone();
                    self.op("Eliminar etiqueta", move || git::delete_tag(&p, &n), move |app, _| match rem {
                        Some(r) => app.delete_remote_tag(r, nn),
                        None => app.ok("Etiqueta eliminada"),
                    });
                    return Out::Close;
                }
            }
            Dialog::DiscardAll { tracked, untracked, with_untracked } => {
                ui.heading("Descartar todos los cambios");
                ui.label(format!("Se descartarán los cambios de {} (preparados y sin preparar).", widgets::plural(*tracked, "archivo con seguimiento", "archivos con seguimiento")));
                if *untracked > 0 {
                    check(ui, with_untracked, &format!("Eliminar también {}", widgets::plural(*untracked, "archivo sin seguimiento", "archivos sin seguimiento")));
                }
                ui.label(widgets::small("Antes se guarda una copia en la lista de stashes, y los archivos sin seguimiento van a la papelera. Los ignorados no se tocan."));
                let (cancel, ok) = buttons(ui, "Descartar todo", true, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    let (Some(p), u) = (path, *with_untracked) else { return Out::Close };
                    self.op("Descartar todo", move || git::discard_all(&p, u), |app, saved| {
                        app.ok("Cambios descartados");
                        app.backup_note(saved);
                    });
                    return Out::Close;
                }
            }
            Dialog::Fetch { remote, delete_gone } => {
                ui.heading("Fetch");
                ui.label(match remote {
                    Some(r) => format!("Descargar las novedades de {r} sin cambiar tus ramas."),
                    None => "Descargar las novedades de todos los remotos sin cambiar tus ramas.".into(),
                });
                check(ui, delete_gone, "Eliminar las ramas locales que se han borrado del remoto");
                ui.label(widgets::small("Solo se eliminan las que ya están fusionadas; las que tienen commits sin fusionar y la rama actual se conservan."));
                let (cancel, ok) = buttons(ui, "Fetch", false, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    self.store.settings.fetch_delete_gone = *delete_gone;
                    self.persist();
                    self.do_fetch(remote.clone(), *delete_gone);
                    return Out::Close;
                }
            }
            Dialog::Pull { remotes, remote, branches, rows, rebase, error } => {
                ui.heading("Pull");
                ui.label("Marca las ramas que quieres actualizar con los cambios del remoto.");
                field_label(ui, "Remoto");
                if widgets::combo(ui, "pull-remote", remote, remotes) {
                    let locals = self.tab().and_then(|t| t.refs.as_ref()).map(|r| r.local.clone()).unwrap_or_default();
                    for row in rows.iter_mut() {
                        if let Some(b) = locals.iter().find(|b| b.name == row.local) {
                            row.branch = pull_source(b, remote, branches);
                        }
                    }
                }
                ui.add_space(4.0);
                let opts: Vec<String> = branches.iter().filter(|(r, _)| r == remote).map(|(_, b)| b.clone()).collect();
                egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                    egui::Grid::new("pull-rows").num_columns(3).spacing([10.0, 6.0]).show(ui, |ui| {
                        // the checked-out branch can pull any remote branch; the others only their counterpart
                        for row in rows.iter_mut().filter(|r| r.current || !r.branch.is_empty()) {
                            ui.add_enabled(!row.branch.is_empty() || row.current, egui::Checkbox::new(&mut row.on, RichText::new(&row.local).strong()));
                            ui.label(widgets::small("←"));
                            ui.horizontal(|ui| {
                                if row.current {
                                    widgets::combo(ui, "pull-branch", &mut row.branch, &opts);
                                    ui.label(widgets::small("rama actual"));
                                } else {
                                    ui.label(format!("{remote}/{}", row.branch));
                                }
                                if row.behind > 0 {
                                    ui.label(widgets::small(format!("↓{}", row.behind)));
                                }
                            });
                            ui.end_row();
                        }
                    });
                });
                if rows.iter().any(|r| r.on && !r.current) {
                    ui.label(widgets::small("Las ramas que no son la actual solo se actualizan si no tienen commits propios sin enviar."));
                }
                check(ui, rebase, "Hacer rebase en lugar de merge (--rebase)");
                err(ui, error);
                let selected: Vec<&PullRow> = rows.iter().filter(|r| r.on && !r.branch.is_empty()).collect();
                let (cancel, ok) = buttons(ui, "Pull", false, !busy && !selected.is_empty());
                if cancel {
                    return Out::Close;
                }
                if ok {
                    let Some(p) = path else { return Out::Close };
                    self.store.settings.pull_rebase = *rebase;
                    self.persist();
                    let (r, rb) = (remote.clone(), *rebase);
                    let jobs: Vec<(String, String, bool)> = selected.iter().map(|x| (x.local.clone(), x.branch.clone(), x.current)).collect();
                    let n = jobs.len();
                    // one after another; the checked-out branch last, since it may stop on conflicts
                    self.remote_op(
                        "Pull",
                        move |h| {
                            let mut failed = Vec::new();
                            let mut current = None;
                            for (local, branch, is_current) in jobs.iter().filter(|j| !j.2).chain(jobs.iter().filter(|j| j.2)) {
                                if h.is_cancelled() {
                                    anyhow::bail!("Cancelado");
                                }
                                let res = if *is_current {
                                    git::pull(&p, Some(&r), Some(branch), rb, Some(h)).map(|o| current = Some(o))
                                } else {
                                    git::fast_forward(&p, &r, branch, local, Some(h))
                                };
                                if let Err(e) = res {
                                    failed.push(format!("{local}: {e}"));
                                }
                            }
                            Ok((current, failed))
                        },
                        move |app, (current, failed): (Option<codesprout_core::OpResult>, Vec<String>)| {
                            if current.as_ref().is_some_and(|c| app.handle_conflicts(c, "El pull")) {
                                return;
                            }
                            if !failed.is_empty() {
                                app.toast(format!("No se pudieron actualizar todas las ramas:\n{}", failed.join("\n")), ToastKind::Warn);
                            } else if n == 1 {
                                app.ok("Pull completado");
                            } else {
                                app.ok(format!("{n} ramas actualizadas"));
                            }
                        },
                    );
                    return Out::Close;
                }
            }
            Dialog::Push { remotes, remote, rows, tags, force, error } => {
                ui.heading("Push");
                ui.label("Marca las ramas que quieres enviar al remoto.");
                field_label(ui, "Remoto");
                if widgets::combo(ui, "push-remote", remote, remotes) {
                    let refs = self.tab().and_then(|t| t.refs.clone()).unwrap_or_default();
                    for row in rows.iter_mut() {
                        if let Some(b) = refs.local.iter().find(|b| b.name == row.local) {
                            *row = PushRow::new(b, remote, &refs, row.on);
                        }
                    }
                }
                ui.add_space(4.0);
                // the remote names get all the width the local ones, the badges and the checks leave
                let font = egui::TextStyle::Button.resolve(ui.style());
                let longest = rows.iter().map(|r| ui.painter().layout_no_wrap(r.local.clone(), font.clone(), egui::Color32::WHITE).size().x).fold(0.0, f32::max);
                let field = (ui.available_width() - longest - 210.0).max(240.0);
                egui::ScrollArea::both().max_height(260.0).show(ui, |ui| {
                    egui::Grid::new("push-rows").num_columns(4).spacing([10.0, 6.0]).show(ui, |ui| {
                        ui.label(widgets::small("Rama local"));
                        ui.label("");
                        ui.label(widgets::small("Rama remota"));
                        ui.label(widgets::small("Seguimiento"));
                        ui.end_row();
                        for row in rows.iter_mut() {
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut row.on, RichText::new(&row.local).strong());
                                if !row.published {
                                    ui.label(widgets::small("nueva"));
                                } else if row.ahead > 0 {
                                    ui.label(widgets::small(format!("↑{}", row.ahead)));
                                }
                            });
                            ui.label(widgets::small("→"));
                            // add_sized: in a grid, desired_width cannot make the column wider
                            ui.add_enabled_ui(row.on, |ui| ui.add_sized([field, ui.spacing().interact_size.y], egui::TextEdit::singleline(&mut row.remote_branch).vertical_align(Align::Center)));
                            ui.add_enabled_ui(row.on, |ui| row.track_check(ui, remote));
                            ui.end_row();
                        }
                    });
                });
                check(ui, tags, "Enviar también las etiquetas anotadas (--follow-tags)");
                ui.checkbox(force, RichText::new("Forzar push (--force-with-lease)").color(theme::p().red));
                err(ui, error);
                let selected: Vec<&PushRow> = rows.iter().filter(|r| r.on).collect();
                let (cancel, ok) = buttons(ui, "Push", false, !busy && !selected.is_empty());
                if cancel {
                    return Out::Close;
                }
                if ok {
                    if let Some(r) = selected.iter().find(|r| r.remote_branch.trim().is_empty()) {
                        *error = Some(format!("Indica la rama remota de {}.", r.local));
                    } else if let Some(p) = path {
                        let untrack: Vec<String> = selected.iter().filter(|r| r.track == Track::Off && r.upstream.is_some()).map(|r| r.local.clone()).collect();
                        let jobs: Vec<PushArgs> = selected
                            .iter()
                            .map(|x| PushArgs { remote: remote.clone(), branch: x.local.clone(), remote_branch: Some(x.remote_branch.trim().to_string()), set_upstream: x.track == Track::On, force: *force, tags: *tags })
                            .collect();
                        let names: Vec<String> = jobs.iter().map(|j| j.branch.clone()).collect();
                        let targets = jobs.iter().map(|j| format!("{remote}/{}", j.remote_branch.as_deref().unwrap_or_default())).collect::<Vec<_>>().join(", ");
                        let run = move |app: &mut App| {
                            app.remote_op(
                                "Push",
                                move |h| {
                                    let mut failed = Vec::new();
                                    for a in &jobs {
                                        if h.is_cancelled() {
                                            anyhow::bail!("Cancelado");
                                        }
                                        let res = git::push(&p, a, Some(h)).and_then(|_| if untrack.contains(&a.branch) { git::unset_upstream(&p, &a.branch) } else { Ok(()) });
                                        if let Err(e) = res {
                                            failed.push(format!("{}: {e}", a.branch));
                                        }
                                    }
                                    Ok(failed)
                                },
                                move |app, failed: Vec<String>| {
                                    if !failed.is_empty() {
                                        app.toast(format!("No se pudieron enviar todas las ramas:\n{}", failed.join("\n")), ToastKind::Warn);
                                    } else if let [name] = names.as_slice() {
                                        app.ok(format!("Push de {name} completado"));
                                    } else {
                                        app.ok(format!("{} ramas enviadas", names.len()));
                                    }
                                },
                            );
                        };
                        if *force {
                            let msg = format!("Se sobrescribirá {targets} con tu versión local. Los commits remotos que no tengas se perderán.");
                            self.confirm("Push forzado", &msg, None, "Forzar push", true, run);
                        } else {
                            run(self);
                        }
                        return Out::Close;
                    }
                }
            }
            Dialog::AddRemote { name, url, error } => {
                ui.heading("Añadir remoto");
                field_label(ui, "Nombre");
                // the first remote comes with its name filled in: only the URL is missing
                let named = !name.is_empty();
                let name_field = text_field(ui, name, "origin");
                field_label(ui, "URL");
                let url_field = text_field(ui, url, "https://github.com/usuario/repo.git");
                self.field_focus.give(if named { &url_field } else { &name_field });
                err(ui, error);
                let (cancel, ok) = buttons(ui, "Añadir", false, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    if name.trim().is_empty() || url.trim().is_empty() {
                        *error = Some("Indica nombre y URL.".into());
                    } else if let Some(p) = path {
                        let (n, u) = (name.trim().to_string(), url.trim().to_string());
                        let label = n.clone();
                        self.op("Añadir remoto", move || git::add_remote(&p, &n, &u), move |app, _| app.ok(format!("Remoto {label} añadido")));
                        return Out::Close;
                    }
                }
            }
            Dialog::EditRemote { name, new_name, url, old_url, error } => {
                ui.heading("Editar remoto");
                field_label(ui, "Nombre");
                self.field_focus.give(&text_field(ui, new_name, "origin"));
                field_label(ui, "URL");
                text_field(ui, url, "");
                err(ui, error);
                let (cancel, ok) = buttons(ui, "Guardar", false, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    let Some(p) = path else { return Out::Close };
                    let (n, nn, u, ou) = (name.clone(), new_name.trim().to_string(), url.trim().to_string(), old_url.clone());
                    self.op(
                        "Editar remoto",
                        move || {
                            if u != ou {
                                git::set_remote_url(&p, &n, &u)?;
                            }
                            if nn != n {
                                git::rename_remote(&p, &n, &nn)?;
                            }
                            Ok(())
                        },
                        |app, _| app.ok("Remoto actualizado"),
                    );
                    return Out::Close;
                }
            }
            Dialog::Clone { url, parent, name, touched, provider, repos, loading, filter, use_ssh, error } => {
                ui.heading("Clonar repositorio");
                // repositories from signed-in accounts
                let accounts = self.store.accounts.clone();
                if !accounts.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(widgets::small("Tus repositorios:"));
                        for a in accounts.iter().filter(|a| hosting::has_api(a.provider, &a.host)) {
                            if ui.selectable_label(*provider == Some(a.provider), format!("{} ({})", a.provider.label(), a.username)).clicked() && !*loading {
                                *provider = Some(a.provider);
                                *loading = true;
                                *repos = None;
                                let (pv, host) = (a.provider, a.host.clone());
                                self.bus.spawn(move || hosting::user_repos(pv, &host), |app, r| {
                                    for d in app.dialogs.iter_mut() {
                                        if let Dialog::Clone { repos, loading, error, .. } = d {
                                            *loading = false;
                                            match &r {
                                                Ok(v) => *repos = Some(v.clone()),
                                                Err(e) => *error = Some(e.to_string()),
                                            }
                                        }
                                    }
                                });
                            }
                        }
                        if *loading {
                            ui.spinner();
                        }
                    });
                    if let Some(list) = repos {
                        ui.horizontal(|ui| {
                            ui.add(egui::TextEdit::singleline(filter).hint_text("Filtrar").desired_width(220.0));
                            ui.checkbox(use_ssh, "Usar SSH");
                        });
                        let q = filter.to_lowercase();
                        egui::Frame::new().fill(theme::p().bg).corner_radius(6).inner_margin(4).show(ui, |ui| {
                            egui::ScrollArea::vertical().max_height(200.0).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                for r in list.iter().filter(|r| q.is_empty() || r.full_name.to_lowercase().contains(&q)) {
                                    let chosen = *url == r.clone_url || *url == r.ssh_url;
                                    let resp = widgets::row(ui, chosen, 24.0, |ui| {
                                        ui.label(&r.full_name);
                                        if r.private {
                                            widgets::pill(ui, "privado", theme::p().muted);
                                        }
                                        ui.label(widgets::small(r.description.chars().take(60).collect::<String>()));
                                    });
                                    if resp.clicked() {
                                        *url = if *use_ssh && !r.ssh_url.is_empty() { r.ssh_url.clone() } else { r.clone_url.clone() };
                                        *touched = false;
                                    }
                                }
                            });
                        });
                    }
                } else {
                    ui.label(widgets::small("Inicia sesión desde «Cuentas» para elegir entre tus repositorios de GitHub, GitLab o Bitbucket."));
                }
                field_label(ui, "URL del repositorio");
                let r = text_field(ui, url, "https://github.com/usuario/proyecto.git");
                self.field_focus.give(&r);
                if (r.changed() || !*touched) && !*touched {
                    let u = url.trim().trim_end_matches('/').trim_end_matches(".git");
                    *name = u.rsplit(['/', '\\', ':']).next().unwrap_or("").to_string();
                }
                field_label(ui, "Carpeta de destino");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(parent).hint_text("Carpeta donde se creará el clon").desired_width(ui.available_width() - 100.0));
                    if ui.button("Examinar…").clicked() {
                        if let Some(d) = pick_folder("Carpeta de destino") {
                            *parent = d.to_string_lossy().into_owned();
                        }
                    }
                });
                if !self.wsl_distros.is_empty() {
                    // cloned there, the repository uses the distro's git
                    ui.horizontal(|ui| {
                        ui.label(widgets::small("Clonar dentro de WSL:"));
                        for distro in self.wsl_distros.clone() {
                            if ui.small_button(&distro).on_hover_text(format!("Tu carpeta personal en {distro}")).clicked() {
                                self.bus.spawn(move || codesprout_core::wsl::home(&distro), |app, r| {
                                    for d in app.dialogs.iter_mut() {
                                        if let Dialog::Clone { parent, error, .. } = d {
                                            match &r {
                                                Ok(home) => *parent = home.to_string_lossy().into_owned(),
                                                Err(e) => *error = Some(e.to_string()),
                                            }
                                        }
                                    }
                                });
                            }
                        }
                    });
                }
                field_label(ui, "Nombre de la carpeta");
                if text_field(ui, name, "proyecto").changed() {
                    *touched = true;
                }
                err(ui, error);
                let (cancel, ok) = buttons(ui, "Clonar", false, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    let (u, dir, n) = (url.trim().to_string(), parent.trim().to_string(), name.trim().to_string());
                    if u.is_empty() {
                        *error = Some("Escribe la URL del repositorio.".into());
                    } else if dir.is_empty() {
                        *error = Some("Elige la carpeta de destino.".into());
                    } else if n.is_empty() || n.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
                        *error = Some("El nombre de la carpeta no es válido.".into());
                    } else {
                        self.store.settings.clone_dir = dir.clone();
                        self.persist();
                        let dest = PathBuf::from(dir).join(n);
                        self.remote_op("Clonar", move |h| git::clone(&u, &dest, Some(h)), |app, p| {
                            app.ok("Repositorio clonado");
                            app.open_resolved(p);
                        });
                        return Out::Close;
                    }
                }
            }
            Dialog::InteractiveRebase { base, base_label, rows, has_merges, error } => {
                ui.heading("Rebase interactivo");
                ui.label(format!("Reescribe los commits posteriores a {base_label}: reordénalos, combínalos, cambia sus mensajes o elimínalos."));
                if *has_merges {
                    widgets::info_box(ui, "Hay commits de fusión en el rango: el rebase los aplanará (desaparecerán los merges).", theme::p().yellow);
                }
                match rows {
                    None => {
                        ui.spinner();
                    }
                    Some(rows) => {
                        ui.label(widgets::small("Orden de aplicación: el primero es el más antiguo."));
                        let mut swap = None;
                        egui::ScrollArea::vertical().max_height(380.0).show(ui, |ui| {
                            let n = rows.len();
                            for (i, r) in rows.iter_mut().enumerate() {
                                egui::Frame::new().fill(theme::p().panel2).corner_radius(6).inner_margin(6).show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        if crate::icons::button_sized(ui, crate::icons::Icon::ChevronUp, "Subir", 20.0, i > 0).clicked() {
                                            swap = Some((i, i - 1));
                                        }
                                        if crate::icons::button_sized(ui, crate::icons::Icon::ChevronDown, "Bajar", 20.0, i + 1 < n).clicked() {
                                            swap = Some((i, i + 1));
                                        }
                                        egui::ComboBox::from_id_salt(("rb-act", i)).selected_text(REBASE_ACTIONS[r.action]).width(190.0).show_ui(ui, |ui| {
                                            for (k, a) in REBASE_ACTIONS.iter().enumerate() {
                                                ui.selectable_value(&mut r.action, k, *a);
                                            }
                                        });
                                        ui.label(RichText::new(&r.commit.hash[..8]).font(theme::mono(11.5)).color(theme::p().muted));
                                        let subj = RichText::new(&r.commit.subject);
                                        ui.label(if r.action == 5 { subj.strikethrough().color(theme::p().muted) } else { subj });
                                    });
                                    if r.action == 1 {
                                        ui.add(egui::TextEdit::multiline(&mut r.message).desired_rows(2).desired_width(f32::INFINITY));
                                    }
                                });
                            }
                        });
                        if let Some((a, b)) = swap {
                            rows.swap(a, b);
                        }
                    }
                }
                err(ui, error);
                let (cancel, ok) = buttons(ui, "Empezar rebase", false, !busy && rows.is_some());
                if cancel {
                    return Out::Close;
                }
                if ok {
                    let entries: Vec<TodoEntry> = rows
                        .as_ref()
                        .unwrap()
                        .iter()
                        .map(|r| TodoEntry {
                            commit: r.commit.clone(),
                            action: match r.action {
                                1 => TodoAction::Reword(r.message.clone()),
                                2 => TodoAction::Squash,
                                3 => TodoAction::Fixup,
                                4 => TodoAction::Edit,
                                5 => TodoAction::Drop,
                                _ => TodoAction::Pick,
                            },
                        })
                        .collect();
                    if let Err(e) = rebase::build_todo(&entries, &std::env::temp_dir()) {
                        *error = Some(e.to_string());
                    } else if let Some(p) = path {
                        let b = base.clone();
                        self.op("Rebase interactivo", move || rebase::run(&p, b.as_deref(), &entries), |app, r| {
                            if !app.handle_conflicts(&r, "El rebase") {
                                app.ok("Rebase interactivo completado");
                            }
                        });
                        return Out::Close;
                    }
                }
            }
            Dialog::FlowInit { cfg, branches, error } => {
                ui.heading("Inicializar git-flow");
                ui.label("git-flow organiza el trabajo en ramas de features, releases y hotfixes. Es compatible con la extensión git-flow.");
                ui.columns(2, |cols| {
                    field_label(&mut cols[0], "Rama de producción");
                    widgets::combo(&mut cols[0], "flow-master", &mut cfg.master, branches);
                    field_label(&mut cols[1], "Rama de desarrollo");
                    self.field_focus.give(&text_field(&mut cols[1], &mut cfg.develop, "develop"));
                });
                ui.columns(3, |cols| {
                    field_label(&mut cols[0], "Prefijo features");
                    text_field(&mut cols[0], &mut cfg.feature, "feature/");
                    field_label(&mut cols[1], "Prefijo releases");
                    text_field(&mut cols[1], &mut cfg.release, "release/");
                    field_label(&mut cols[2], "Prefijo hotfixes");
                    text_field(&mut cols[2], &mut cfg.hotfix, "hotfix/");
                });
                field_label(ui, "Prefijo de las etiquetas de versión");
                text_field(ui, &mut cfg.version_tag, "v (opcional)");
                err(ui, error);
                let (cancel, ok) = buttons(ui, "Inicializar", false, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    let (Some(p), c) = (path, cfg.clone()) else { return Out::Close };
                    self.op("Inicializar git-flow", move || flow::init(&p, &c), |app, _| {
                        app.ok("git-flow inicializado");
                        app.open_flow_after_init();
                    });
                    return Out::Close;
                }
            }
            Dialog::Flow { cfg, kind, current, name, keep, tag_msg, pending, error } => {
                // read live: the files can change while the dialog is open
                let changes = self.tab().map_or(0, |t| t.change_count());
                ui.heading("git-flow");
                let mut start = false;
                let mut finish = None;
                match current {
                    // on a feature, release or hotfix the only thing to do is finish it
                    Some(n) => {
                        let branch = format!("{}{n}", cfg.prefix(*kind));
                        let target = if *kind == FlowKind::Feature { cfg.develop.clone() } else { format!("{} y {}", cfg.master, cfg.develop) };
                        ui.label(RichText::new(format!("Finalizar {} {branch}", kind.label().to_lowercase())).strong());
                        ui.label(widgets::small(format!("Se fusiona en {target}.")));
                        ui.add_space(4.0);
                        if *kind != FlowKind::Feature {
                            field_label(ui, "Mensaje de la etiqueta");
                            self.field_focus.give(&text_field(ui, tag_msg, "Opcional"));
                        }
                        check(ui, keep, "Conservar la rama después de finalizar");
                        err(ui, error);
                        ui.add_space(6.0);
                        widgets::right_row(ui, |ui| {
                            if widgets::primary_button(ui, "Finalizar", !busy).clicked() {
                                finish = Some(n.clone());
                            }
                        });
                    }
                    None => {
                        ui.horizontal(|ui| {
                            for k in FlowKind::ALL {
                                ui.selectable_value(kind, k, k.label());
                            }
                        });
                        ui.separator();
                        let prefix = cfg.prefix(*kind);
                        let base = if *kind == FlowKind::Hotfix { &cfg.master } else { &cfg.develop };
                        ui.label(RichText::new(format!("Empezar {} nueva", kind.label().to_lowercase())).strong());
                        ui.label(widgets::small(format!("Se crea {prefix}<nombre> desde {base}.")));
                        ui.horizontal(|ui| {
                            let field = ui.add(egui::TextEdit::singleline(name).hint_text(if *kind == FlowKind::Feature { "nombre" } else { "versión, p. ej. 1.2.0" }).desired_width(260.0));
                            self.field_focus.give(&field);
                            if field.changed() {
                                *name = git::branch_name_input(name);
                            }
                            start = widgets::primary_button(ui, "Empezar", !busy && !git::branch_name(name).is_empty()).clicked();
                        });
                        if changes > 0 {
                            ui.add_space(4.0);
                            let n = widgets::plural(changes, "archivo con cambios sin confirmar", "archivos con cambios sin confirmar");
                            ui.label(RichText::new(format!("Tienes {n}. ¿Qué hago con ellos?")).strong());
                            ui.radio_value(pending, PendingChanges::Carry, "Llevarlos a la nueva rama");
                            ui.radio_value(pending, PendingChanges::Stash, "Guardarlos en un stash y empezar limpia");
                        }
                        err(ui, error);
                    }
                }
                ui.add_space(6.0);
                let close = widgets::right_row(ui, |ui| ui.button("Cerrar").clicked()).inner;
                if start {
                    if self.blocked_by_operation() {
                        return Out::Close;
                    }
                    let (Some(p), k, n) = (path.clone(), *kind, git::branch_name(name)) else { return Out::Close };
                    let pc = if changes > 0 { Some(*pending) } else { None };
                    self.op("git-flow: empezar", move || flow::start(&p, k, &n, pc.unwrap_or_default()), move |app, r| {
                        if r.conflicts {
                            app.toast(r.output.clone(), ToastKind::Warn);
                            app.set_view(crate::repo_state::View::Changes);
                        } else {
                            let b = &r.output;
                            app.ok(match pc {
                                Some(PendingChanges::Carry) => format!("Rama {b} creada con tus cambios"),
                                Some(PendingChanges::Stash) => format!("Rama {b} creada; tus cambios quedan en un stash"),
                                None => format!("Rama {b} creada"),
                            });
                        }
                    });
                    return Out::Close;
                }
                if let Some(n) = finish {
                    if self.blocked_by_operation() {
                        return Out::Close;
                    }
                    let (k, o) = (*kind, FinishOptions { keep_branch: *keep, tag_message: tag_msg.clone(), no_tag: false });
                    self.with_pending("Finalizar", None, move |app, pending| {
                        let Some(p) = app.active_path() else { return };
                        let work = move || crate::actions::stash_first(&p, pending, "finalizar").and_then(|_| flow::finish(&p, k, &n, &o));
                        app.op("git-flow: finalizar", work, move |app, r| {
                            if r.conflicts {
                                app.toast(r.output.clone(), ToastKind::Warn);
                                app.set_view(crate::repo_state::View::Changes);
                            } else {
                                let last = r.output.lines().last().unwrap_or("Finalizado");
                                app.ok(crate::actions::stashed_note(last, pending));
                            }
                        });
                    });
                    return Out::Close;
                }
                if close {
                    return Out::Close;
                }
            }
            Dialog::CreatePr { remote, title, body, source, target, locals, targets, draft, error } => {
                ui.heading("Nueva pull request");
                match remote {
                    None => {
                        widgets::info_box(ui, "No se ha reconocido ningún remoto de GitHub, GitLab, Bitbucket o Azure DevOps en este repositorio.", theme::p().yellow);
                        if ui.button("Cerrar").clicked() {
                            return Out::Close;
                        }
                        return Out::Keep;
                    }
                    Some(r) => {
                        ui.label(widgets::small(format!("{} · {}", r.provider.label(), r.path)));
                    }
                }
                let r = remote.clone().unwrap();
                ui.columns(2, |cols| {
                    field_label(&mut cols[0], "Desde (rama)");
                    widgets::combo(&mut cols[0], "pr-source", source, locals);
                    field_label(&mut cols[1], "Hacia");
                    widgets::combo(&mut cols[1], "pr-target", target, targets);
                });
                field_label(ui, "Título");
                self.field_focus.give(&text_field(ui, title, ""));
                field_label(ui, "Descripción");
                ui.add(egui::TextEdit::multiline(body).desired_rows(5).desired_width(f32::INFINITY));
                check(ui, draft, "Crear como borrador");
                let ahead_unpushed = self
                    .tab()
                    .and_then(|t| t.refs.as_ref())
                    .and_then(|rf| rf.local.iter().find(|b| &b.name == source))
                    .is_some_and(|b| b.upstream.is_none() || b.ahead > 0);
                if ahead_unpushed {
                    widgets::info_box(ui, "Esta rama tiene commits sin enviar o no existe en el remoto: haz push antes de crear la pull request.", theme::p().yellow);
                }
                err(ui, error);
                ui.add_space(8.0);
                let mut act = 0;
                widgets::right_row(ui, |ui| {
                    if hosting::has_api(r.provider, &r.host) && widgets::primary_button(ui, "Crear", !busy).clicked() {
                        act = 1;
                    }
                    if ui.button("Abrir en el navegador").clicked() {
                        act = 2;
                    }
                    if ui.button("Cancelar").clicked() {
                        act = 3;
                    }
                });
                match act {
                    1 => {
                        let (t, b, s, tg, dr) = (title.clone(), body.clone(), source.clone(), target.clone(), *draft);
                        self.op("Crear pull request", move || hosting::create_pull_request(&r, &t, &b, &s, &tg, dr), |app, url| {
                            app.ok("Pull request creada");
                            let _ = open::that(&url);
                            if let Some(k) = app.active_key() {
                                app.load_prs(&k);
                            }
                        });
                        return Out::Close;
                    }
                    2 => {
                        let _ = open::that(r.new_pr_url(source, target));
                        return Out::Close;
                    }
                    3 => return Out::Close,
                    _ => {}
                }
            }
            Dialog::LfsTrack { pattern, error } => {
                ui.heading("Seguir archivos con LFS");
                ui.label("Los archivos que coincidan se guardarán con Git LFS (se añade a .gitattributes).");
                self.field_focus.give(&text_field(ui, pattern, "*.psd"));
                err(ui, error);
                let (cancel, ok) = buttons(ui, "Añadir", false, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    let (Some(p), pt) = (path, pattern.clone()) else { return Out::Close };
                    self.op("LFS track", move || extras::lfs_track(&p, &pt), |app, _| {
                        app.ok("Patrón añadido a .gitattributes");
                        if let Some(k) = app.active_key() {
                            app.load_lfs(&k);
                        }
                    });
                    return Out::Close;
                }
            }
            Dialog::SubmoduleAdd { url, path: sub, error } => {
                ui.heading("Añadir submódulo");
                field_label(ui, "URL");
                self.field_focus.give(&text_field(ui, url, "https://github.com/usuario/libreria.git"));
                field_label(ui, "Carpeta dentro del repositorio");
                text_field(ui, sub, "vendor/libreria");
                err(ui, error);
                let (cancel, ok) = buttons(ui, "Añadir", false, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    let (Some(p), u, s) = (path, url.clone(), sub.clone()) else { return Out::Close };
                    self.remote_op("Añadir submódulo", move |h| extras::submodule_add(&p, &u, &s, Some(h)), |app, _| {
                        app.ok("Submódulo añadido");
                        if let Some(k) = app.active_key() {
                            app.load_submodules(&k);
                        }
                    });
                    return Out::Close;
                }
            }
            Dialog::WorktreeAdd { path: wt, branch, new_branch, error } => {
                ui.heading("Nuevo worktree");
                ui.label("Un worktree es otra carpeta con otra rama del mismo repositorio, para trabajar en paralelo.");
                field_label(ui, "Carpeta");
                // it opens with a folder suggested: only the branch is missing
                let suggested = !wt.is_empty();
                let folder_field = ui.horizontal(|ui| {
                    let field = ui.add(egui::TextEdit::singleline(wt).desired_width(ui.available_width() - 100.0));
                    if ui.button("Examinar…").clicked() {
                        if let Some(d) = pick_folder("Carpeta del worktree") {
                            *wt = d.to_string_lossy().into_owned();
                        }
                    }
                    field
                });
                field_label(ui, "Rama");
                let branch_field = text_field(ui, branch, "");
                self.field_focus.give(if suggested { &branch_field } else { &folder_field.inner });
                check(ui, new_branch, "Crear la rama nueva");
                err(ui, error);
                let (cancel, ok) = buttons(ui, "Crear", false, !busy);
                if cancel {
                    return Out::Close;
                }
                if ok {
                    if wt.trim().is_empty() || branch.trim().is_empty() {
                        *error = Some("Indica la carpeta y la rama.".into());
                    } else if let Some(p) = path {
                        let (w, b, nb) = (PathBuf::from(wt.trim()), branch.trim().to_string(), *new_branch);
                        self.op("Crear worktree", move || extras::worktree_add(&p, &w, &b, nb), |app, _| {
                            app.ok("Worktree creado");
                            if let Some(k) = app.active_key() {
                                app.load_worktrees(&k);
                            }
                        });
                        return Out::Close;
                    }
                }
            }
            Dialog::Accounts { host, provider, pending, error, gcm, browsers, browser } => {
                return self.accounts_body(ui, host, provider, pending, error, gcm, browsers, browser);
            }
            Dialog::Settings(s) => return self.settings_body(ui, s),
            Dialog::Update { error } => {
                if self.update_body(ui, error) {
                    return Out::Close;
                }
            }
        }
        Out::Keep
    }

    #[allow(clippy::too_many_arguments)]
    fn accounts_body(&mut self, ui: &mut egui::Ui, host: &mut String, provider: &mut Provider, pending: &mut Option<(String, OpHandle)>, error: &mut Option<String>, gcm: &mut Option<bool>, browsers: &mut Option<Browsers>, browser: &mut Option<usize>) -> Out {
        let c = theme::p();
        ui.heading("Cuentas");
        if gcm.is_none() {
            *gcm = Some(credentials::gcm_configured());
        }
        ui.label("Inicia sesión una vez y CodeSprout (y Git) usarán esa sesión para clonar, hacer push y gestionar pull requests. El inicio de sesión se hace en el navegador, con el SSO de tu organización si lo tiene.");
        match (&self.gcm_version, *gcm) {
            (None, _) => {
                widgets::info_box(ui, "No se encontró Git Credential Manager. Viene incluido con Git para Windows; en macOS y Linux instálalo desde github.com/git-ecosystem/git-credential-manager.", c.yellow);
            }
            (Some(_), Some(false)) => {
                widgets::info_box(ui, "Git Credential Manager está instalado pero no es tu gestor de credenciales.", c.yellow);
                if ui.button("Usar Git Credential Manager").clicked() {
                    match credentials::configure_gcm() {
                        Ok(()) => *gcm = Some(true),
                        Err(e) => *error = Some(e.to_string()),
                    }
                }
            }
            (Some(v), _) => {
                ui.label(widgets::small(format!("Git Credential Manager {v}")));
            }
        }
        ui.add_space(6.0);
        let mut logout = None;
        if self.store.accounts.is_empty() {
            ui.label(widgets::muted("Todavía no has iniciado sesión en ninguna plataforma."));
        }
        for (i, a) in self.store.accounts.iter().enumerate() {
            egui::Frame::new().fill(c.panel2).corner_radius(6).inner_margin(8).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    crate::icons::show(ui, crate::icons::Icon::User, 16.0, c.accent);
                    ui.label(RichText::new(&a.username).strong());
                    ui.label(widgets::muted(format!("{} · {}", a.provider.label(), a.host)));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Cerrar sesión").clicked() {
                            logout = Some(i);
                        }
                    });
                });
            });
        }
        if let Some(i) = logout {
            let a = self.store.accounts.remove(i);
            let _ = credentials::logout(&a);
            self.persist();
        }
        ui.separator();
        ui.label(RichText::new("Iniciar sesión").strong());
        ui.horizontal(|ui| {
            for p in Provider::ALL {
                if ui.selectable_label(*provider == p, p.label()).clicked() {
                    *provider = p;
                    *host = p.default_host().to_string();
                }
            }
        });
        ui.horizontal(|ui| {
            ui.label(widgets::small("Servidor"));
            ui.add(egui::TextEdit::singleline(host).desired_width(240.0)).on_hover_text("Cámbialo para servidores propios (GitHub Enterprise, GitLab autoalojado…)");
        });
        // again when coming back to the app: the user may have just used another browser
        let back = ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::WindowFocused(true))));
        if browsers.is_none() || (back && pending.is_none()) {
            let found = browser::detect();
            *browser = (!found.default_is_enough).then_some(0);
            *browsers = Some(found);
        }
        let open = browsers.as_ref().filter(|_| provider.can_choose_browser()).map(|b| b.list.as_slice()).unwrap_or_default();
        if *provider == Provider::AzureDevOps {
            ui.label(widgets::small("Añade tu organización al servidor: dev.azure.com/mi-organizacion"));
        }
        if !open.is_empty() {
            const DEFAULT: &str = "El predeterminado del sistema";
            ui.add_enabled_ui(pending.is_none(), |ui| {
                ui.horizontal(|ui| {
                    ui.label(widgets::small("Navegador"));
                    let selected: &str = browser.and_then(|i| open.get(i)).map_or(DEFAULT, |b| b.label.as_str());
                    egui::ComboBox::from_id_salt("login-browser").selected_text(selected).width(380.0).truncate().show_ui(ui, |ui| {
                        for (i, b) in open.iter().enumerate() {
                            ui.selectable_value(browser, Some(i), &b.label);
                        }
                        ui.selectable_value(browser, None, DEFAULT);
                    });
                });
            });
            if browser.is_some_and(|i| i < open.len()) {
                ui.label(widgets::small(if provider.device_code() {
                    "Se abrirá ahí la página de GitHub para que escribas un código. Comprueba en ella que la cuenta es la que quieres."
                } else {
                    "Entrarás con la cuenta que tenga la sesión abierta en ese navegador."
                }));
            }
        }
        err(ui, error);
        ui.add_space(8.0);
        if let Some((msg, op)) = pending {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.add(egui::Label::new(if op.is_cancelled() { "Cancelando…" } else { msg.as_str() }).wrap());
            });
        }
        let mut close = false;
        widgets::right_row(ui, |ui| {
            match pending {
                Some((_, op)) => {
                    if ui.add_enabled(!op.is_cancelled(), egui::Button::new("Cancelar")).clicked() {
                        op.cancel();
                    }
                }
                None => {
                    let enabled = self.gcm_version.is_some() && *gcm == Some(true) && !host.trim().is_empty();
                    if widgets::primary_button(ui, &format!("Iniciar sesión en {}", provider.label()), enabled).clicked() {
                        let (pv, h) = (*provider, credentials::clean_host(*provider, host));
                        let chosen = browser.and_then(|i| open.get(i)).cloned();
                        // without choosing a browser GCM would answer with the stored account
                        if chosen.is_none() && pv != Provider::GitHub && self.store.accounts.iter().any(|a| a.provider == pv && a.host == h) {
                            *error = Some(format!("Ya has iniciado sesión en {h}. Cierra esa sesión para entrar con otra cuenta."));
                            return;
                        }
                        let op = OpHandle::default();
                        let msg = match &chosen {
                            Some(_) if pv.device_code() => "Escribe en el navegador el código que muestra Git Credential Manager…".to_string(),
                            _ if matches!(pv, Provider::GitLab | Provider::Bitbucket) => "Elige el navegador en la ventana de Git Credential Manager y completa ahí el inicio de sesión…".to_string(),
                            _ => format!("Completa el inicio de sesión en el navegador ({h})…"),
                        };
                        *pending = Some((msg, op.clone()));
                        *error = None;
                        self.bus.spawn(move || credentials::login(pv, &h, chosen.as_ref(), &op), |app, r| {
                            let mut msg = None;
                            match &r {
                                Ok(Some(a)) => {
                                    // each Azure DevOps organization uses a single account
                                    let single = a.provider == Provider::AzureDevOps;
                                    app.store.accounts.retain(|x| !(x.host == a.host && (single || x.username == a.username)));
                                    app.store.accounts.push(a.clone());
                                    app.persist();
                                    msg = Some(format!("Sesión iniciada como {} en {}", a.username, a.provider.label()));
                                }
                                Ok(None) | Err(_) => {}
                            }
                            for d in app.dialogs.iter_mut() {
                                if let Dialog::Accounts { pending, error, .. } = d {
                                    *pending = None;
                                    if let Err(e) = &r {
                                        *error = Some(e.to_string());
                                    }
                                }
                            }
                            if let Some(m) = msg {
                                app.ok(m);
                            }
                        });
                    }
                    if ui.button("Cerrar").clicked() {
                        close = true;
                    }
                }
            }
        });
        if close {
            Out::Close
        } else {
            Out::Keep
        }
    }

    fn settings_body(&mut self, ui: &mut egui::Ui, s: &mut SettingsState) -> Out {
        ui.heading("Ajustes");
        // Some(true): check integrity, Some(false): optimize
        let mut maintenance: Option<bool> = None;
        egui::ScrollArea::vertical().max_height(520.0).show(ui, |ui| {
            ui.columns(2, |cols| {
                field_label(&mut cols[0], "Tema");
                egui::ComboBox::from_id_salt("theme").selected_text(match s.theme {
                    ThemePref::Dark => "Oscuro",
                    ThemePref::Light => "Claro",
                    ThemePref::System => "Según el sistema",
                }).show_ui(&mut cols[0], |ui| {
                    ui.selectable_value(&mut s.theme, ThemePref::Dark, "Oscuro");
                    ui.selectable_value(&mut s.theme, ThemePref::Light, "Claro");
                    ui.selectable_value(&mut s.theme, ThemePref::System, "Según el sistema");
                });
                field_label(&mut cols[1], "Fetch automático");
                egui::ComboBox::from_id_salt("autofetch").selected_text(if s.auto_fetch == 0 { "Desactivado".to_string() } else { format!("Cada {} minutos", s.auto_fetch) }).show_ui(&mut cols[1], |ui| {
                    for m in [0, 5, 10, 15, 30] {
                        ui.selectable_value(&mut s.auto_fetch, m, if m == 0 { "Desactivado".to_string() } else { format!("Cada {m} minutos") });
                    }
                });
            });
            field_label(ui, "Commits a cargar en el historial (100 – 1.000.000)");
            ui.add(egui::TextEdit::singleline(&mut s.max_commits).desired_width(140.0));
            check(ui, &mut s.word_diff, "Resaltar las palabras cambiadas dentro de cada línea");
            check(ui, &mut s.sign_commits, "Firmar los commits por defecto (GPG/SSH)");
            check(ui, &mut s.check_updates, "Buscar actualizaciones de CodeSprout automáticamente");
            if let Some(p) = &s.repo {
                ui.separator();
                ui.label(RichText::new(format!("Repositorio · {}", p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())).strong());
                ui.columns(2, |cols| {
                    field_label(&mut cols[0], "Nombre del autor");
                    text_field(&mut cols[0], &mut s.name, "Tu nombre");
                    field_label(&mut cols[1], "Email");
                    text_field(&mut cols[1], &mut s.email, "tu@email.com");
                });
                check(ui, &mut s.global, "Guardar la identidad para todos los repositorios (global)");
                ui.separator();
                ui.label(RichText::new("Herramientas externas").strong());
                ui.columns(2, |cols| {
                    field_label(&mut cols[0], "Herramienta de diff (diff.tool)");
                    text_field(&mut cols[0], &mut s.diff_tool, "vscode, bc, meld, kdiff3…");
                    field_label(&mut cols[1], "Herramienta de fusión (merge.tool)");
                    text_field(&mut cols[1], &mut s.merge_tool, "vscode, bc, meld, kdiff3…");
                });
                ui.label(widgets::small("Usa los nombres que entiende git (git difftool --tool-help). Para VS Code: «vscode», configurado con difftool.vscode.cmd."));
                ui.separator();
                ui.label(RichText::new("Git").strong());
                check(ui, &mut s.rerere, "Recordar cómo resuelvo los conflictos y reutilizarlo (rerere, global)");
                ui.label(widgets::small("Si vuelve a aparecer un conflicto que ya resolviste (por ejemplo, al repetir un rebase), Git aplica tu resolución. Revisa el archivo y márcalo como resuelto."));
                ui.horizontal(|ui| {
                    if ui.button("Comprobar integridad").on_hover_text("Verifica cada objeto con su hash y que no falte ninguno (git fsck)").clicked() {
                        maintenance = Some(true);
                    }
                    if ui.button("Optimizar").on_hover_text("Empaqueta los objetos y limpia lo que ya no hace falta (git maintenance)").clicked() {
                        maintenance = Some(false);
                    }
                });
            }
            ui.separator();
            ui.label(RichText::new("Acciones personalizadas").strong());
            ui.label(widgets::small("Programas que aparecen en los menús contextuales. En los argumentos puedes usar $REPO, $SHA, $FILE y $BRANCH."));
            let mut remove = None;
            for (i, a) in s.actions.iter_mut().enumerate() {
                egui::Frame::new().fill(theme::p().panel2).corner_radius(6).inner_margin(8).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut a.name).hint_text("Nombre").desired_width(160.0));
                        egui::ComboBox::from_id_salt(("scope", i)).selected_text(a.scope.label()).show_ui(ui, |ui| {
                            for sc in [ActionScope::Commit, ActionScope::File, ActionScope::Repo] {
                                ui.selectable_value(&mut a.scope, sc, sc.label());
                            }
                        });
                        ui.checkbox(&mut a.show_output, "Mostrar salida");
                        if crate::icons::button(ui, crate::icons::Icon::Trash, "Quitar").clicked() {
                            remove = Some(i);
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut a.program).hint_text("Programa (p. ej. code)").desired_width(160.0));
                        ui.add(egui::TextEdit::singleline(&mut a.args).hint_text("Argumentos (p. ej. --goto $FILE)").desired_width(f32::INFINITY));
                    });
                });
            }
            if let Some(i) = remove {
                s.actions.remove(i);
            }
            if ui.button("Añadir acción").clicked() {
                s.actions.push(CustomAction { name: "Nueva acción".into(), ..Default::default() });
            }
        });
        if let (Some(check), Some(p)) = (maintenance, s.repo.clone()) {
            self.run_maintenance(p, check);
        }
        let mut error = None;
        let (cancel, ok) = buttons(ui, "Guardar", false, true);
        if cancel {
            return Out::Close;
        }
        if ok {
            let mc: usize = match s.max_commits.trim().replace('.', "").parse() {
                Ok(v) if (100..=1_000_000).contains(&v) => v,
                _ => {
                    error = Some("El número de commits debe estar entre 100 y 1.000.000.");
                    0
                }
            };
            if error.is_none() {
                if let Some(p) = &s.repo {
                    let res = (|| -> anyhow::Result<()> {
                        if (s.name.trim(), s.email.trim()) != (s.original.0.as_str(), s.original.1.as_str()) {
                            git::set_identity(p, &s.name, &s.email, s.global)?;
                        }
                        if s.diff_tool.trim() != s.original.2 {
                            git::set_config(p, "diff.tool", &s.diff_tool, true)?;
                        }
                        if s.merge_tool.trim() != s.original.3 {
                            git::set_config(p, "merge.tool", &s.merge_tool, true)?;
                        }
                        if s.rerere != s.original_rerere {
                            git::set_config(p, "rerere.enabled", if s.rerere { "true" } else { "false" }, true)?;
                        }
                        Ok(())
                    })();
                    if let Err(e) = res {
                        self.toast(e.to_string(), ToastKind::Error);
                    }
                }
                let st = &mut self.store.settings;
                let reload = mc != st.max_commits;
                st.theme = s.theme;
                st.max_commits = mc;
                st.auto_fetch_min = s.auto_fetch;
                st.word_diff = s.word_diff;
                st.sign_commits = s.sign_commits;
                st.check_updates = s.check_updates;
                st.custom_actions = s.actions.iter().filter(|a| !a.name.trim().is_empty() && !a.program.trim().is_empty()).cloned().collect();
                for t in &mut self.tabs {
                    t.sign = s.sign_commits;
                }
                self.persist();
                self.ok("Ajustes guardados");
                if reload {
                    self.refresh(true);
                }
                return Out::Close;
            }
        }
        if let Some(e) = error {
            widgets::error_box(ui, e);
        }
        Out::Keep
    }

    // ---------------------------------------------------------------- openers

    /// With `start` the dialog opens on that commit; without it, on HEAD, and the commit selected
    /// in the history is only the suggestion if the user prefers to choose one.
    pub fn open_new_branch(&mut self, start: Option<String>) {
        let Some(t) = self.tab() else { return };
        if !t.has_head() {
            return;
        }
        let from_commit = start.is_some();
        let hash = start.or_else(|| t.selected.clone().filter(|h| t.commit(h).is_some()));
        let picker = CommitPicker { hash, filter: String::new(), reveal: true };
        self.dialogs.push(Dialog::NewBranch { name: String::new(), from_commit, picker, checkout: true, error: None });
    }

    pub fn open_rename_branch(&mut self, name: String) {
        self.dialogs.push(Dialog::RenameBranch { new: name.clone(), old: name, error: None });
    }

    pub fn open_delete_branch(&mut self, name: String) {
        let Some(t) = self.tab() else { return };
        let b = t.refs.as_ref().and_then(|r| r.local.iter().find(|b| b.name == name)).cloned();
        let upstream = b.and_then(|b| match (b.upstream_remote, b.upstream_branch, b.upstream, b.gone) {
            (Some(r), Some(br), Some(label), false) => Some((r, br, label)),
            _ => None,
        });
        self.dialogs.push(Dialog::DeleteBranch { name, force: false, remote_too: false, upstream });
    }

    pub fn open_merge(&mut self) {
        if self.blocked_by_operation() {
            return;
        }
        let Some(r) = self.tab().and_then(|t| t.refs.clone()) else { return };
        let cur = r.current_branch.clone();
        let options: Vec<String> = r
            .local
            .iter()
            .filter(|b| Some(&b.name) != cur.as_ref())
            .map(|b| b.name.clone())
            .chain(r.remote.iter().map(|b| b.name.clone()))
            .collect();
        if options.is_empty() {
            self.toast("No hay otras ramas que fusionar.", ToastKind::Info);
            return;
        }
        self.dialogs.push(Dialog::Merge { target: options[0].clone(), options, fixed: None, no_ff: false });
    }

    pub fn open_merge_into(&mut self, reference: String, label: String) {
        if self.blocked_by_operation() {
            return;
        }
        self.dialogs.push(Dialog::Merge { options: vec![], target: reference, fixed: Some(label), no_ff: false });
    }

    pub fn open_reset(&mut self, hash: String) {
        let label = self.tab().and_then(|t| t.commit(&hash)).map(|c| format!("{} · {}", &hash[..8], c.subject)).unwrap_or_else(|| hash.clone());
        self.dialogs.push(Dialog::Reset { hash, label, mode: ResetMode::Mixed });
    }

    pub fn open_tag(&mut self, hash: String) {
        let remotes = self.tab().and_then(|t| t.refs.as_ref()).map(|r| r.remotes.clone()).unwrap_or_default();
        let remote = if remotes.iter().any(|r| r == "origin") { "origin".into() } else { remotes.first().cloned().unwrap_or_default() };
        self.dialogs.push(Dialog::Tag { hash, name: String::new(), msg: String::new(), push: false, remote, remotes, sign: false, error: None });
    }

    pub fn open_delete_tag(&mut self, name: String) {
        let remotes = self.tab().and_then(|t| t.refs.as_ref()).map(|r| r.remotes.clone()).unwrap_or_default();
        let remote = if remotes.iter().any(|r| r == "origin") { Some("origin".to_string()) } else { remotes.first().cloned() };
        self.dialogs.push(Dialog::DeleteTag { name, remote, remote_too: false });
    }

    pub fn open_discard_all(&mut self) {
        let Some(s) = self.tab().and_then(|t| t.status.clone()) else { return };
        let untracked = s.unstaged.iter().filter(|f| f.is_untracked()).count();
        self.dialogs.push(Dialog::DiscardAll { tracked: s.change_count() - untracked, untracked, with_untracked: false });
    }

    pub fn open_pull(&mut self) {
        if self.blocked_by_operation() {
            return;
        }
        let Some(r) = self.tab().and_then(|t| t.refs.clone()) else { return };
        if r.remotes.is_empty() {
            return self.toast("Este repositorio no tiene remotos.", ToastKind::Warn);
        }
        let Some(b) = r.current_local().cloned() else {
            return self.toast("No estás en ninguna rama (HEAD separado). Cambia a una rama para hacer pull.", ToastKind::Warn);
        };
        let remote = r.default_remote(Some(&b)).unwrap_or_default();
        let branches: Vec<(String, String)> = r.remote.iter().map(|x| (x.remote.clone(), x.branch.clone())).collect();
        let mut rows: Vec<PullRow> = r.local.iter().map(|l| PullRow { local: l.name.clone(), current: l.current, behind: l.behind, branch: pull_source(l, &remote, &branches), on: l.current }).collect();
        // the current branch first; when it has no counterpart, offer the first branch of the remote
        rows.sort_by_key(|x| !x.current);
        if let Some(c) = rows.first_mut().filter(|c| c.current && c.branch.is_empty()) {
            c.branch = branches.iter().find(|(r, _)| r == &remote).map(|(_, b)| b.clone()).unwrap_or_default();
        }
        self.dialogs.push(Dialog::Pull { remotes: r.remotes.clone(), remote, branches, rows, rebase: self.store.settings.pull_rebase, error: None });
    }

    pub fn open_push(&mut self, branch: Option<String>) {
        let Some(r) = self.tab().and_then(|t| t.refs.clone()) else { return };
        if r.remotes.is_empty() {
            return self.toast("Este repositorio no tiene remotos. Añade uno desde la barra lateral.", ToastKind::Warn);
        }
        let Some(initial) = branch.and_then(|n| r.local.iter().find(|b| b.name == n).cloned()).or_else(|| r.current_local().cloned()).or_else(|| r.local.first().cloned()) else {
            return self.toast("No hay ramas locales que enviar.", ToastKind::Warn);
        };
        let remote = r.default_remote(Some(&initial)).unwrap_or_default();
        let mut rows: Vec<PushRow> = r
            .local
            .iter()
            .map(|l| PushRow::new(l, &remote, &r, l.name == initial.name))
            .collect();
        rows.sort_by_key(|x| !x.on);
        self.dialogs.push(Dialog::Push { remotes: r.remotes.clone(), remote, rows, tags: false, force: false, error: None });
    }

    pub fn open_add_remote(&mut self) {
        let has_origin = self.tab().and_then(|t| t.refs.as_ref()).is_some_and(|r| r.remotes.iter().any(|x| x == "origin"));
        self.dialogs.push(Dialog::AddRemote { name: if has_origin { String::new() } else { "origin".into() }, url: String::new(), error: None });
    }

    pub fn open_edit_remote(&mut self, name: String) {
        let url = self.active_path().and_then(|p| git::remotes_info(&p).ok()).and_then(|l| l.into_iter().find(|r| r.name == name)).map(|r| r.url).unwrap_or_default();
        self.dialogs.push(Dialog::EditRemote { new_name: name.clone(), name, old_url: url.clone(), url, error: None });
    }

    pub fn open_clone(&mut self, url: Option<String>) {
        self.dialogs.push(Dialog::Clone {
            url: url.unwrap_or_default(),
            parent: self.store.settings.clone_dir.clone(),
            name: String::new(),
            touched: false,
            provider: None,
            repos: None,
            loading: false,
            filter: String::new(),
            use_ssh: false,
            error: None,
        });
    }

    pub fn open_interactive_rebase(&mut self, base: Option<String>) {
        let Some(t) = self.tab() else { return };
        let Some(p) = self.active_path() else { return };
        if let Some(s) = t.status.as_ref().and_then(|s| s.state) {
            return self.toast(format!("{}: termínala o abórtala antes de seguir.", s.label()), ToastKind::Warn);
        }
        if t.change_count() > 0 {
            return self.toast("Confirma o guarda en stash tus cambios antes de un rebase interactivo.", ToastKind::Warn);
        }
        let base_label = match &base {
            Some(h) => t.commit(h).map(|c| format!("{} · {}", &h[..8], c.subject)).unwrap_or_else(|| h.clone()),
            None => "el inicio del historial".into(),
        };
        self.dialogs.push(Dialog::InteractiveRebase { base: base.clone(), base_label, rows: None, has_merges: false, error: None });
        self.bus.spawn(move || rebase::plan(&p, base.as_deref()), |app, r| {
            for d in app.dialogs.iter_mut() {
                if let Dialog::InteractiveRebase { rows, has_merges, error, .. } = d {
                    match &r {
                        Ok(plan) => {
                            *has_merges = plan.has_merges;
                            *rows = Some(plan.commits.iter().zip(&plan.messages).map(|(c, m)| RebaseRow { message: m.clone(), commit: c.clone(), action: 0 }).collect());
                            if plan.commits.is_empty() {
                                *error = Some("No hay commits que reescribir después de ese punto.".into());
                            }
                        }
                        Err(e) => *error = Some(e.to_string()),
                    }
                }
            }
        });
    }

    pub fn open_flow(&mut self) {
        let Some(t) = self.tab() else { return };
        let Some(r) = &t.refs else { return };
        match t.flow.clone() {
            Some(cfg) => {
                let on = r.current_branch.as_deref().and_then(|b| FlowKind::ALL.into_iter().find_map(|k| b.strip_prefix(cfg.prefix(k)).filter(|n| !n.is_empty()).map(|n| (k, n.to_string()))));
                let (kind, current) = on.map_or((FlowKind::Feature, None), |(k, n)| (k, Some(n)));
                self.dialogs.push(Dialog::Flow { cfg, kind, current, name: String::new(), keep: false, tag_msg: String::new(), pending: PendingChanges::Carry, error: None })
            }
            None => {
                let branches: Vec<String> = r.local.iter().map(|b| b.name.clone()).collect();
                let master = ["main", "master"].iter().find(|n| branches.iter().any(|b| b == *n)).map(|s| s.to_string()).or_else(|| r.current_branch.clone()).unwrap_or_else(|| "main".into());
                self.dialogs.push(Dialog::FlowInit { cfg: FlowConfig { master, ..Default::default() }, branches, error: None });
            }
        }
    }

    fn open_flow_after_init(&mut self) {
        if let Some(p) = self.active_path() {
            if let Some(cfg) = flow::config(&p) {
                if let Some(t) = self.tab_mut() {
                    t.flow = Some(cfg);
                }
                self.open_flow();
            }
        }
    }

    /// `git fsck` (`check`) or `git maintenance`, with progress and cancel.
    pub fn run_maintenance(&mut self, repo: PathBuf, check: bool) {
        if check {
            self.remote_op("Comprobar integridad", move |h| extras::check_integrity(&repo, Some(h)), |app, problems: Vec<String>| {
                if problems.is_empty() {
                    app.ok("El repositorio está en buen estado");
                } else {
                    app.progress = None;
                    let text = format!("git fsck ha encontrado problemas:\n\n{}", problems.join("\n"));
                    app.dialogs.push(Dialog::output("Comprobar integridad", &text));
                }
            });
        } else {
            self.remote_op("Optimizar", move |h| extras::optimize(&repo, Some(h)), |app, _| app.ok("Repositorio optimizado"));
        }
    }

    /// Asks before undoing the last operation read from the reflog.
    pub fn open_undo(&mut self) {
        let Some(u) = self.tab().and_then(|t| t.undo.clone()) else { return };
        if self.blocked_by_operation() {
            return;
        }
        match u.kind.clone() {
            UndoKind::Checkout { previous } => {
                let label = if previous.len() == 40 { previous[..8].to_string() } else { previous.clone() };
                let msg = format!("Volverás a {label}, donde estabas antes («{}»).", u.action);
                self.confirm("Deshacer", &msg, None, "Deshacer", false, move |app| {
                    app.with_pending("Deshacer", Some(label.clone()), move |app, pending| app.run_undo(u, pending, label));
                });
            }
            UndoKind::Move { branch, target, soft } => {
                let after = if soft { "Sus cambios volverán al área de preparación." } else { "Tus cambios sin confirmar se conservan." };
                let msg = format!("Se deshará «{}»: {branch} volverá a {}. {after}", u.action, &target[..8.min(target.len())]);
                let detail = if u.published {
                    "Esos commits ya están en el remoto: para quitarlos también de allí tendrás que hacer push forzado; si no, el próximo pull los traerá de vuelta. Puedes rehacerlo pulsando «Deshacer» otra vez."
                } else {
                    "Puedes rehacerlo pulsando «Deshacer» otra vez."
                };
                self.confirm("Deshacer", &msg, Some(detail.into()), "Deshacer", u.published, move |app| app.run_undo(u, None, branch));
            }
        }
    }

    /// `dest`: the branch or commit a checkout goes back to, or the branch that moves.
    fn run_undo(&mut self, u: Undo, pending: Option<PendingChanges>, dest: String) {
        let Some(p) = self.active_path() else { return };
        let pc = pending.unwrap_or_default();
        let checkout = matches!(u.kind, UndoKind::Checkout { .. });
        let ok = if checkout { format!("Has vuelto a {dest}") } else { format!("Deshecho: {dest} ha vuelto atrás") };
        self.op(
            "Deshacer",
            move || if checkout { git::switch_with(&p, pc, &dest, || history::undo(&p, &u)) } else { history::undo(&p, &u).map(|_| Default::default()) },
            move |app, r| app.switch_done(&r, pending, ok),
        );
    }

    pub fn open_create_pr(&mut self, source: Option<String>) {
        let Some(t) = self.tab() else { return };
        let Some(r) = t.refs.clone() else { return };
        let Some(p) = self.active_path() else { return };
        let remote = t.prs.remote.clone().or_else(|| find_remote_ref(&p));
        let source = source.or(r.current_branch.clone()).unwrap_or_default();
        let rem = r.default_remote(None).unwrap_or_default();
        let mut targets: Vec<String> = r.remote.iter().filter(|b| b.remote == rem && b.branch != source).map(|b| b.branch.clone()).collect();
        if targets.is_empty() {
            targets = r.local.iter().filter(|b| b.name != source).map(|b| b.name.clone()).collect();
        }
        let target = ["develop", "main", "master"].iter().find(|n| targets.iter().any(|t| t == *n)).map(|s| s.to_string()).or_else(|| targets.first().cloned()).unwrap_or_default();
        let title = t
            .commits
            .iter()
            .find(|c| r.local.iter().any(|b| b.name == source && b.hash == c.hash))
            .map(|c| c.subject.clone())
            .unwrap_or_else(|| source.replace(['-', '_', '/'], " "));
        self.dialogs.push(Dialog::CreatePr {
            remote,
            title,
            body: String::new(),
            locals: r.local.iter().map(|b| b.name.clone()).collect(),
            source,
            target,
            targets,
            draft: false,
            error: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use eframe::egui::{Event, Id};

    /// The real app without a window. `_new_kittest` is not part of eframe's documented API: it
    /// can change when updating it. The settings are only saved by `update`, which is not called.
    fn app(ctx: &egui::Context) -> App {
        App::new(&eframe::CreationContext::_new_kittest(ctx.clone()), Store::default())
    }

    /// Returns when egui wants to draw again.
    fn frame(app: &mut App, ctx: &egui::Context, notice: bool, events: Vec<Event>) -> std::time::Duration {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 800.0))),
            events,
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| {
            app.show_dialogs(ctx);
            if notice {
                egui::Modal::new(Id::new("notice")).show(ctx, |ui| ui.label("Hecho"));
            }
        });
        output.viewport_output[&egui::ViewportId::ROOT].repaint_delay
    }

    fn text(s: &str) -> Vec<Event> {
        vec![Event::Text(s.into())]
    }

    fn key(key: Key) -> Vec<Event> {
        vec![Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() }]
    }

    fn add_remote(name: &str) -> Dialog {
        Dialog::AddRemote { name: name.into(), url: String::new(), error: None }
    }

    fn remote_fields(app: &App) -> (&str, &str) {
        match &app.dialogs[0] {
            Dialog::AddRemote { name, url, .. } => (name, url),
            _ => unreachable!(),
        }
    }

    #[test]
    fn dialogs_open_ready_to_type() {
        let s = String::new;
        let branch = || String::from("rama");
        let flow = |kind, current: Option<&str>| Dialog::Flow {
            cfg: FlowConfig::default(),
            kind,
            current: current.map(String::from),
            name: s(),
            keep: false,
            tag_msg: s(),
            pending: PendingChanges::Carry,
            error: None,
        };
        let worktree = |path: &str| Dialog::WorktreeAdd { path: path.into(), branch: s(), new_branch: true, error: None };
        // each dialog with the field that has to get what is typed
        macro_rules! case {
            ($dialog:expr, $variant:ident, $field:ident $(. $sub:ident)?) => {
                ($dialog, (|d| match d {
                    Dialog::$variant { $field, .. } => &$field$(.$sub)?,
                    _ => unreachable!(),
                }) as fn(&Dialog) -> &String)
            };
        }
        let cases = [
            case!(Dialog::identity_needed("falta"), IdentityNeeded, name),
            case!(Dialog::stash(), Stash, msg),
            case!(Dialog::checkout_remote("origin/rama".into(), branch(), false), CheckoutRemote, name),
            case!(Dialog::NewBranch { name: s(), from_commit: false, picker: CommitPicker { hash: None, filter: s(), reveal: true }, checkout: true, error: None }, NewBranch, name),
            case!(Dialog::RenameBranch { old: branch(), new: branch(), error: None }, RenameBranch, new),
            case!(Dialog::Tag { hash: "0".repeat(40), name: s(), msg: s(), push: false, remote: s(), remotes: vec![], sign: false, error: None }, Tag, name),
            case!(add_remote(""), AddRemote, name),
            case!(add_remote("origin"), AddRemote, url),
            case!(Dialog::EditRemote { name: "origin".into(), new_name: "origin".into(), url: s(), old_url: s(), error: None }, EditRemote, new_name),
            case!(Dialog::Clone { url: s(), parent: s(), name: s(), touched: false, provider: None, repos: None, loading: false, filter: s(), use_ssh: false, error: None }, Clone, url),
            case!(Dialog::FlowInit { cfg: FlowConfig::default(), branches: vec![branch()], error: None }, FlowInit, cfg.develop),
            case!(flow(FlowKind::Feature, None), Flow, name),
            case!(flow(FlowKind::Release, Some("1.0")), Flow, tag_msg),
            case!(
                Dialog::CreatePr { remote: RemoteRef::parse("https://github.com/usuario/repo.git"), title: branch(), body: s(), source: branch(), target: s(), locals: vec![], targets: vec![], draft: false, error: None },
                CreatePr,
                title
            ),
            case!(Dialog::LfsTrack { pattern: s(), error: None }, LfsTrack, pattern),
            case!(Dialog::SubmoduleAdd { url: s(), path: s(), error: None }, SubmoduleAdd, url),
            case!(worktree(""), WorktreeAdd, path),
            case!(worktree("C:/repo-2"), WorktreeAdd, branch),
        ];
        let ctx = egui::Context::default();
        let mut app = app(&ctx);
        for (i, (dialog, field)) in cases.into_iter().enumerate() {
            let expected = format!("{}x", field(&dialog));
            app.dialogs.push(dialog);
            frame(&mut app, &ctx, false, vec![]);
            frame(&mut app, &ctx, false, text("x"));
            assert_eq!(field(&app.dialogs[0]), &expected, "case {i}");
            frame(&mut app, &ctx, false, key(Key::Escape));
            assert!(app.dialogs.is_empty(), "case {i}");
        }
    }

    #[test]
    fn the_focus_is_not_taken_back_from_the_user() {
        let ctx = egui::Context::default();
        let mut app = app(&ctx);
        app.dialogs.push(add_remote(""));
        frame(&mut app, &ctx, false, vec![]);
        frame(&mut app, &ctx, false, text("a"));
        frame(&mut app, &ctx, false, key(Key::Tab));
        frame(&mut app, &ctx, false, text("b"));
        assert_eq!(remote_fields(&app), ("a", "b"));
        // nor when the user leaves the fields
        ctx.memory_mut(|m| m.surrender_focus(m.focused().unwrap()));
        frame(&mut app, &ctx, false, vec![]);
        frame(&mut app, &ctx, false, text("c"));
        assert_eq!(remote_fields(&app), ("a", "b"));
    }

    #[test]
    fn a_dialog_under_a_notice_gets_the_focus_when_it_closes() {
        let ctx = egui::Context::default();
        let mut app = app(&ctx);
        app.dialogs.push(add_remote(""));
        for _ in 0..4 {
            frame(&mut app, &ctx, true, text("a"));
        }
        assert_eq!(remote_fields(&app), ("", ""));
        // the modals finish fading in
        for _ in 0..30 {
            frame(&mut app, &ctx, true, vec![]);
        }
        let waiting = frame(&mut app, &ctx, true, vec![]);
        assert!(!waiting.is_zero(), "draws all the time while the notice is there");
        let closed = frame(&mut app, &ctx, false, vec![]);
        assert!(closed.as_millis() <= 100, "the cursor does not show up until the user does something");
        frame(&mut app, &ctx, false, text("b"));
        assert_eq!(remote_fields(&app), ("b", ""));
    }

    #[test]
    fn a_dialog_gets_the_focus_back_when_the_one_above_closes() {
        let ctx = egui::Context::default();
        let mut app = app(&ctx);
        app.dialogs.push(add_remote(""));
        frame(&mut app, &ctx, false, vec![]);
        frame(&mut app, &ctx, false, text("a"));
        app.dialogs.push(Dialog::error("Error", "algo ha fallado"));
        frame(&mut app, &ctx, false, vec![]);
        frame(&mut app, &ctx, false, text("b"));
        frame(&mut app, &ctx, false, key(Key::Escape));
        assert_eq!(app.dialogs.len(), 1);
        frame(&mut app, &ctx, false, vec![]);
        frame(&mut app, &ctx, false, vec![]);
        frame(&mut app, &ctx, false, text("c"));
        // the name is already there, so now it is the URL that is missing
        assert_eq!(remote_fields(&app), ("a", "c"));
    }
}

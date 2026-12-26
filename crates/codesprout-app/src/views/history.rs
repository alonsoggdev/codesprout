//! History view: branch explorer (or list), search, and the commit detail panel.

use codesprout_core::history::SearchMode;
use codesprout_core::repo::CommitOrder;
use codesprout_core::{Commit, FileChange, RemoteBranch};
use eframe::egui::{self, vec2, Align, Layout, RichText};

use super::Defer;
use crate::app::App;
use crate::icons::{self, Icon};
use crate::repo_state::{RefKind, View, WORKTREE};
use crate::store::ActionScope;
use crate::theme;
use crate::widgets;

pub fn show(ui: &mut egui::Ui, app: &mut App, idx: usize, defer: &mut Defer) {
    header(ui, app, idx, defer);
    let avail = ui.available_rect_before_wrap();
    let detail_h = app.store.settings.detail_height.clamp(140.0, (avail.height() - 140.0).max(140.0));
    let top = egui::Rect::from_min_max(avail.min, egui::pos2(avail.max.x, avail.max.y - detail_h - 4.0));
    let split = egui::Rect::from_min_max(egui::pos2(avail.min.x, top.max.y), egui::pos2(avail.max.x, top.max.y + 4.0));
    let bottom = egui::Rect::from_min_max(egui::pos2(avail.min.x, split.max.y), avail.max);

    let has_results = app.tabs[idx].search.results.is_some() || app.tabs[idx].search.running || app.tabs[idx].search.error.is_some();
    let mut top_ui = ui.new_child(egui::UiBuilder::new().max_rect(top));
    if has_results {
        let results_w = 360.0f32.min(top.width() * 0.45);
        let left = egui::Rect::from_min_max(top.min, egui::pos2(top.max.x - results_w, top.max.y));
        let right = egui::Rect::from_min_max(egui::pos2(left.max.x, top.min.y), top.max);
        let mut l = top_ui.new_child(egui::UiBuilder::new().max_rect(left));
        main_area(&mut l, app, idx, defer);
        let mut r = top_ui.new_child(egui::UiBuilder::new().max_rect(right));
        search_results(&mut r, app, idx, defer);
    } else {
        main_area(&mut top_ui, app, idx, defer);
    }
    let c = theme::p();
    ui.painter().rect_filled(split, 0.0, c.border);
    let nh = widgets::splitter_h(ui, "detail-split", split, detail_h, 140.0, avail.height() - 140.0, true);
    if (nh - app.store.settings.detail_height).abs() > 0.5 {
        app.store.settings.detail_height = nh;
        app.persist();
    }
    let mut b = ui.new_child(egui::UiBuilder::new().max_rect(bottom));
    detail(&mut b, app, idx, defer);
    ui.allocate_rect(avail, egui::Sense::hover());
}

fn main_area(ui: &mut egui::Ui, app: &mut App, idx: usize, defer: &mut Defer) {
    super::explorer::show(ui, app, idx, defer)
}

fn header(ui: &mut egui::Ui, app: &mut App, idx: usize, defer: &mut Defer) {
    let c = theme::p();
    let focus = std::mem::take(&mut app.focus_search);
    let s = &mut app.store.settings;
    let t = &mut app.tabs[idx];
    egui::Frame::new().fill(c.panel).inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let mut narrow = false;
        ui.horizontal(|ui| {
            // quick filter (dims the commits that don't match)
            icons::show(ui, Icon::Search, 14.0, c.muted);
            let r = ui.add(egui::TextEdit::singleline(&mut t.explorer.filter).hint_text("Filtrar: mensaje, autor, hash, rama…").desired_width(220.0));
            if focus {
                r.request_focus();
            }
            if r.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                t.explorer.filter.clear();
            }
            ui.separator();
            // server-side search
            egui::ComboBox::from_id_salt("search-mode").selected_text(t.search.mode.label()).width(150.0).show_ui(ui, |ui| {
                for m in SearchMode::ALL {
                    ui.selectable_value(&mut t.search.mode, m, m.label());
                }
            });
            let r = ui.add(egui::TextEdit::singleline(&mut t.search.query).hint_text("Buscar en todo el historial").desired_width(200.0));
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if enter || ui.add_enabled(!t.search.query.trim().is_empty(), egui::Button::new("Buscar")).clicked() {
                defer.push(Box::new(|a| a.run_search()));
            }
            // the controls on the right need about 420 px
            narrow = ui.available_width() < 420.0;
            if !narrow {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| view_controls(ui, s, t, defer));
            }
        });
        if narrow {
            // not enough room on one line: the view controls go on a second one
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| view_controls(ui, s, t, defer));
            });
        }
    });
}

/// Lane spacing, "all branches", commit order and "go to HEAD" (laid out right to left).
fn view_controls(ui: &mut egui::Ui, s: &mut crate::store::Settings, t: &mut crate::repo_state::RepoTab, defer: &mut Defer) {
    if icons::button(ui, Icon::Target, "Ir a HEAD").clicked() {
        if let Some(h) = t.refs.as_ref().and_then(|r| r.head.clone()) {
            defer.push(Box::new(move |a| a.select_commit(h, true)));
        }
    }
    if icons::button(ui, Icon::Plus, "Separar las ramas del gráfico").clicked() {
        s.zoom = (s.zoom * 1.2).min(2.5);
    }
    if icons::button(ui, Icon::Minus, "Juntar las ramas del gráfico").clicked() {
        s.zoom = (s.zoom / 1.2).max(0.4);
    }
    ui.separator();
    let mut all = s.all_branches;
    if ui.checkbox(&mut all, "Todas las ramas").changed() {
        s.all_branches = all;
        defer.push(Box::new(|a| {
            a.persist();
            a.refresh(true);
        }));
    }
    let mut order = s.commit_order;
    egui::ComboBox::from_id_salt("commit-order")
        .selected_text(order.label())
        .width(110.0)
        .show_ui(ui, |ui| {
            for o in CommitOrder::ALL {
                ui.selectable_value(&mut order, o, o.label()).on_hover_text(o.hint());
            }
        })
        .response
        .on_hover_text("Orden de los commits");
    if order != s.commit_order {
        s.commit_order = order;
        let searching = t.search.results.is_some();
        defer.push(Box::new(move |a| {
            a.persist();
            // every pane of a split screen shows the new order
            a.refresh_visible(true);
            if searching {
                a.run_search();
            }
        }));
    }
}

/// Whether a commit matches the quick filter.
pub fn matches(t: &crate::repo_state::RepoTab, c: &Commit, q: &str) -> bool {
    c.subject.to_lowercase().contains(q)
        || c.author.to_lowercase().contains(q)
        || c.email.to_lowercase().contains(q)
        || c.hash.starts_with(q)
        || t.ref_map.get(&c.hash).is_some_and(|v| v.iter().any(|r| r.name.to_lowercase().contains(q)))
}

pub fn ref_badges(ui: &mut egui::Ui, refs: Option<&Vec<crate::repo_state::RefBadge>>) {
    let Some(refs) = refs else { return };
    let c = theme::p();
    for r in refs.iter().take(3) {
        let (color, prefix) = match r.kind {
            RefKind::Branch { current: true } => (c.accent, "✓ "),
            RefKind::Branch { .. } => (c.accent, ""),
            RefKind::Head => (c.red, ""),
            RefKind::Remote => (c.purple, "☁ "),
            RefKind::Tag => (c.yellow, "⏷ "),
        };
        widgets::pill(ui, format!("{prefix}{}", r.name), color);
    }
    if refs.len() > 3 {
        widgets::pill(ui, format!("+{}", refs.len() - 3), c.muted).on_hover_text(refs.iter().skip(3).map(|r| r.name.clone()).collect::<Vec<_>>().join("\n"));
    }
}

pub fn double_click_commit(app: &mut App, hash: String) {
    let Some(t) = app.tab() else { return };
    if hash == WORKTREE {
        return app.set_view(View::Changes);
    }
    let Some(r) = &t.refs else { return };
    if r.head.as_deref() == Some(hash.as_str()) {
        return;
    }
    match r.local.iter().find(|b| b.hash == hash && !b.current) {
        Some(b) => {
            let n = b.name.clone();
            app.checkout_branch(n)
        }
        None => app.checkout_commit(hash),
    }
}

fn search_results(ui: &mut egui::Ui, app: &mut App, idx: usize, defer: &mut Defer) {
    let c = theme::p();
    let t = &mut app.tabs[idx];
    egui::Frame::new().fill(c.panel).stroke(egui::Stroke::new(1.0_f32, c.border)).inner_margin(8).show(ui, |ui| {
        ui.set_min_size(ui.available_size());
        ui.horizontal(|ui| {
            let n = t.search.results.as_ref().map_or(0, |r| r.len());
            ui.label(RichText::new(format!("Resultados · {n}")).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icons::button(ui, Icon::Close, "Cerrar búsqueda").clicked() {
                    t.search.results = None;
                    t.search.error = None;
                }
            });
        });
        if t.search.running {
            ui.spinner();
        }
        if let Some(e) = &t.search.error {
            widgets::error_box(ui, e);
        }
        let Some(results) = &t.search.results else { return };
        if results.is_empty() {
            ui.label(widgets::muted("Ningún commit coincide."));
        }
        egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, 40.0, results.len(), |ui, range| {
            for cm in &results[range] {
                let sel = t.selected.as_deref() == Some(cm.hash.as_str());
                let width = ui.available_width();
                let (rect, r) = ui.allocate_exact_size(vec2(width, 40.0), egui::Sense::click());
                if sel {
                    ui.painter().rect_filled(rect, 5.0, c.sel);
                } else if r.hovered() {
                    ui.painter().rect_filled(rect, 5.0, c.hover);
                }
                let p = ui.painter().with_clip_rect(rect.shrink(4.0));
                p.text(rect.min + vec2(8.0, 12.0), egui::Align2::LEFT_CENTER, &cm.subject, egui::FontId::proportional(13.0), c.text);
                p.text(rect.min + vec2(8.0, 29.0), egui::Align2::LEFT_CENTER, format!("{} · {} · {}", &cm.hash[..8], cm.author, widgets::rel_time(cm.time)), egui::FontId::proportional(11.0), c.muted);
                if r.clicked() {
                    let h = cm.hash.clone();
                    defer.push(Box::new(move |a| a.reveal_commit(&h)));
                }
                let commit = cm.clone();
                r.context_menu(|ui| commit_menu(ui, &commit, defer));
            }
        });
    });
}

// ---------------------------------------------------------------- detail panel

/// Narrowest the commit's data and its diff can get.
const DETAIL_MIN: f32 = 260.0;

/// Width of the commit's data for a panel of width `total`: what the user chose, if it fits.
fn detail_left_width(total: f32, chosen: Option<f32>) -> f32 {
    chosen.unwrap_or_else(|| (total * 0.36).min(460.0)).clamp(DETAIL_MIN, (total - DETAIL_MIN).max(DETAIL_MIN))
}

pub fn detail(ui: &mut egui::Ui, app: &mut App, idx: usize, defer: &mut Defer) {
    let c = theme::p();
    let t = &app.tabs[idx];
    if t.selected.as_deref() == Some(WORKTREE) {
        ui.vertical_centered(|ui| {
            ui.add_space(40.0);
            ui.label(RichText::new("Cambios sin confirmar").size(15.0));
            if widgets::primary_button(ui, "Ver cambios", true).clicked() {
                defer.push(Box::new(|a| a.set_view(View::Changes)));
            }
        });
        return;
    }
    let Some(d) = t.detail.clone() else {
        if t.detail_loading {
            ui.centered_and_justified(|ui| ui.spinner());
        } else {
            widgets::placeholder(ui, Icon::Commit, "Selecciona un commit", "Haz clic en un commit del historial");
        }
        return;
    };
    let rect = ui.available_rect_before_wrap();
    let left_w = detail_left_width(rect.width(), app.store.settings.detail_width);
    let left = egui::Rect::from_min_max(rect.min, egui::pos2(rect.min.x + left_w, rect.max.y));
    let split = egui::Rect::from_min_max(egui::pos2(left.max.x, rect.min.y), egui::pos2(left.max.x + 4.0, rect.max.y));
    let right = egui::Rect::from_min_max(egui::pos2(split.max.x, rect.min.y), rect.max);
    let stash = t.refs.as_ref().and_then(|r| r.stashes.iter().find(|s| s.hash == d.hash)).cloned();
    // only what the user drags is saved: a narrow window must not change the width they chose
    if let Some(w) = widgets::splitter_v(ui, "detail-columns", split, left_w, DETAIL_MIN, rect.width() - DETAIL_MIN) {
        app.store.settings.detail_width = Some(w);
        app.persist();
    }
    let mut lu = ui.new_child(egui::UiBuilder::new().max_rect(left.shrink(10.0)));
    egui::ScrollArea::vertical().id_salt("detail-left").auto_shrink([false, false]).show(&mut lu, |ui| {
        if let Some(s) = &stash {
            widgets::pill(ui, format!("stash · {}", s.reference), c.purple);
        }
        let (subject, body) = d.message.split_once('\n').map(|(a, b)| (a, b.trim())).unwrap_or((d.message.as_str(), ""));
        ui.add(egui::Label::new(RichText::new(subject).strong().size(14.5)).wrap());
        if !body.is_empty() {
            ui.add(egui::Label::new(RichText::new(body).color(c.text2)).wrap());
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(30.0, 30.0), egui::Sense::hover());
            ui.painter().circle_filled(r.center(), 15.0, widgets::hash_color(&d.email));
            ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, widgets::initials(&d.author), egui::FontId::proportional(12.0), egui::Color32::WHITE);
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&d.author).strong());
                    // cut, or it would push the scroll bar out of a narrow column
                    ui.add(egui::Label::new(widgets::muted(format!("<{}>", d.email))).truncate());
                });
                ui.label(widgets::small(format!("{} · {}", widgets::rel_time(d.time), widgets::full_time(d.time))));
            });
        });
        egui::Grid::new("kv").num_columns(2).spacing(vec2(12.0, 4.0)).show(ui, |ui| {
            ui.label(widgets::small("Commit"));
            ui.horizontal(|ui| {
                if ui.link(RichText::new(&d.hash[..12]).font(theme::mono(12.0))).on_hover_text("Copiar hash").clicked() {
                    let h = d.hash.clone();
                    let ctx = ui.ctx().clone();
                    defer.push(Box::new(move |a| a.copy(&ctx, h, "Hash copiado")));
                }
                if icons::button_sized(ui, Icon::Copy, "Copiar hash completo", 20.0, true).clicked() {
                    let h = d.hash.clone();
                    let ctx = ui.ctx().clone();
                    defer.push(Box::new(move |a| a.copy(&ctx, h, "Hash copiado")));
                }
            });
            ui.end_row();
            if !d.parents.is_empty() {
                ui.label(widgets::small(if d.parents.len() > 1 { "Padres" } else { "Padre" }));
                ui.horizontal(|ui| {
                    for p in &d.parents {
                        if ui.link(RichText::new(&p[..8]).font(theme::mono(12.0))).clicked() {
                            let h = p.clone();
                            defer.push(Box::new(move |a| a.reveal_commit(&h)));
                        }
                    }
                });
                ui.end_row();
            }
            if d.committer != d.author {
                ui.label(widgets::small("Committer"));
                ui.label(format!("{} · {}", d.committer, widgets::rel_time(d.commit_time)));
                ui.end_row();
            }
            if let Some(sg) = d.signature.as_ref().filter(|s| s.is_signed()) {
                ui.label(widgets::small("Firma"));
                let color = match sg.code {
                    'G' | 'U' => c.green,
                    'B' | 'R' => c.red,
                    _ => c.yellow,
                };
                widgets::pill(ui, sg.label(), color).on_hover_text(format!("{}\nClave: {}", sg.signer, sg.key));
                ui.end_row();
            }
        });
        ui.add_space(6.0);
        ui.label(widgets::small(format!("ARCHIVOS · {}", d.files.len())));
        if d.files.is_empty() {
            ui.label(widgets::muted("Este commit no modifica archivos."));
        }
        let selected = app.tabs[idx].detail_file;
        for (i, f) in d.files.iter().enumerate() {
            let r = widgets::row(ui, selected == Some(i), 24.0, |ui| file_label(ui, f)).on_hover_text(match &f.orig {
                Some(o) => format!("{o} → {}", f.path),
                None => f.path.clone(),
            });
            if r.clicked() {
                defer.push(Box::new(move |a| {
                    if let Some(t) = a.tab_mut() {
                        t.detail_file = Some(i);
                        let k = t.key.clone();
                        a.load_detail_diff(&k);
                    }
                }));
            }
            let (base, hash) = d.file_range(i);
            let (f, hash, base) = (f.clone(), hash.to_string(), base.to_string());
            r.context_menu(|ui| commit_file_menu(ui, &f, &hash, &base, defer));
        }
    });
    let mut ru = ui.new_child(egui::UiBuilder::new().max_rect(right));
    let t = &mut app.tabs[idx];
    match &mut t.detail_diff {
        Some(m) => {
            let f = m.file.clone();
            let (base, hash) = m.range.clone().unwrap_or_else(|| (d.base.clone(), d.hash.clone()));
            super::diff::header(&mut ru, &f.path, f.orig.as_deref(), |ui| {
                if icons::button(ui, Icon::History, "Historial del archivo").clicked() {
                    let p = f.path.clone();
                    defer.push(Box::new(move |a| a.open_file_history(&p)));
                }
                if icons::button(ui, Icon::User, "Blame en este commit").clicked() {
                    let (p, h) = (f.path.clone(), hash.clone());
                    defer.push(Box::new(move |a| a.open_blame(&p, Some(h))));
                }
                if icons::button(ui, Icon::External, "Abrir en la herramienta de diff externa").clicked() {
                    let ff = f.clone();
                    defer.push(Box::new(move |a| a.open_difftool(&ff, false, Some((base, hash)))));
                }
            });
            let acts = super::diff::body(&mut ru, m, &mut app.store.settings);
            super::diff::apply_actions(acts, defer);
        }
        None if d.files.is_empty() => widgets::placeholder(&mut ru, Icon::File, "Sin archivos", ""),
        None => {
            ru.centered_and_justified(|ui| ui.spinner());
        }
    }
}

pub fn file_label(ui: &mut egui::Ui, f: &FileChange) {
    let c = theme::p();
    widgets::status_badge(ui, &f.status);
    let (dir, base) = widgets::split_path(&f.path);
    let mut job = egui::text::LayoutJob::default();
    let font = egui::FontId::proportional(13.0);
    job.append(base, 0.0, egui::TextFormat { color: c.text, font_id: font.clone(), ..Default::default() });
    if !dir.is_empty() {
        job.append(&format!("  {dir}"), 0.0, egui::TextFormat { color: c.muted, font_id: egui::FontId::proportional(12.0), ..Default::default() });
    }
    if let Some(o) = &f.orig {
        job.append(&format!("  ← {o}"), 0.0, egui::TextFormat { color: c.purple, font_id: egui::FontId::proportional(12.0), ..Default::default() });
    }
    ui.add(egui::Label::new(job).truncate().selectable(false));
}

// ---------------------------------------------------------------- context menus

fn mi(ui: &mut egui::Ui, text: &str, enabled: bool) -> bool {
    let r = ui.add_enabled(enabled, egui::Button::new(text));
    if r.clicked() {
        ui.close_menu();
        true
    } else {
        false
    }
}

fn mi_danger(ui: &mut egui::Ui, text: &str, enabled: bool) -> bool {
    let r = ui.add_enabled(enabled, egui::Button::new(RichText::new(text).color(theme::p().red)));
    if r.clicked() {
        ui.close_menu();
        true
    } else {
        false
    }
}

pub fn commit_menu(ui: &mut egui::Ui, c: &Commit, defer: &mut Defer) {
    let short = c.hash[..8].to_string();
    ui.label(widgets::small(format!("{short} · {}", c.subject.chars().take(50).collect::<String>())));
    ui.separator();
    let (h, s, merge) = (c.hash.clone(), c.subject.clone(), c.parents.len() > 1);
    macro_rules! act {
        ($text:expr, $f:expr) => {
            if mi(ui, $text, true) {
                let (h, s) = (h.clone(), s.clone());
                let _ = &s;
                defer.push(Box::new(move |a: &mut App| $f(a, h, s)));
            }
        };
    }
    act!("Checkout de este commit…", |a: &mut App, h, _| a.checkout_commit(h));
    act!("Crear rama aquí…", |a: &mut App, h, _| a.open_new_branch(Some(h)));
    act!("Crear etiqueta aquí…", |a: &mut App, h, _| a.open_tag(h));
    ui.separator();
    act!("Merge en la rama actual…", |a: &mut App, h: String, _| {
        let l = h[..8].to_string();
        a.open_merge_into(h, l)
    });
    act!("Rebase de la rama actual sobre este commit…", |a: &mut App, h: String, _| {
        let l = h[..8].to_string();
        a.rebase_onto(h, l)
    });
    act!("Rebase interactivo desde aquí…", |a: &mut App, h, _| a.open_interactive_rebase(Some(h)));
    act!("Cherry-pick…", move |a: &mut App, h, s| a.cherry_pick(h, s, merge));
    act!("Revertir commit…", move |a: &mut App, h, s| a.revert_commit(h, s, merge));
    act!("Reset de la rama actual a este commit…", |a: &mut App, h, _| a.open_reset(h));
    ui.separator();
    act!("Comparar con la versión actual (HEAD)", |a: &mut App, h: String, _| {
        let l = h[..8].to_string();
        a.open_compare(h, "HEAD".into(), l, "HEAD".into())
    });
    act!("Comparar con el commit marcado (Ctrl+clic)", |a: &mut App, h: String, _| {
        match a.tab().and_then(|t| t.compare_with.clone()) {
            Some(o) if o != h => {
                let (lo, lh) = (o[..8].to_string(), h[..8].to_string());
                a.open_compare(o, h, lo, lh)
            }
            _ => a.toast("Marca primero otro commit con Ctrl+clic.", crate::app::ToastKind::Info),
        }
    });
    act!("Guardar como parche…", |a: &mut App, h: String, _| {
        if let Some(dir) = crate::actions::pick_folder("Carpeta donde guardar el parche") {
            if let Some(p) = a.active_path() {
                a.op("Crear parche", move || codesprout_core::extras::create_patches(&p, &[h], &dir), |a, files| {
                    a.ok(format!("Parche guardado: {}", files.first().map(|f| f.display().to_string()).unwrap_or_default()))
                });
            }
        }
    });
    act!("Exportar como archivo (zip)…", |a: &mut App, h: String, _| {
        if let Some(file) = rfd::FileDialog::new().set_file_name(format!("{}.zip", &h[..8])).add_filter("Zip", &["zip"]).add_filter("Tar", &["tar", "tar.gz"]).save_file() {
            if let Some(p) = a.active_path() {
                a.op("Exportar", move || codesprout_core::extras::archive(&p, &h, &file), |a, _| a.ok("Archivo exportado"));
            }
        }
    });
    custom_actions_menu(ui, ActionScope::Commit, Some(h.clone()), None, defer);
    ui.separator();
    if mi(ui, "Copiar hash", true) {
        ui.ctx().copy_text(h.clone());
    }
    if mi(ui, "Copiar mensaje", true) {
        ui.ctx().copy_text(s.clone());
    }
}

pub fn custom_actions_menu(ui: &mut egui::Ui, scope: ActionScope, sha: Option<String>, file: Option<String>, defer: &mut Defer) {
    let actions: Vec<(usize, String)> = ui.ctx().data(|d| d.get_temp::<Vec<(usize, String, ActionScope)>>(egui::Id::new("custom-actions"))).unwrap_or_default().into_iter().filter(|(_, _, s)| *s == scope).map(|(i, n, _)| (i, n)).collect();
    if actions.is_empty() {
        return;
    }
    ui.separator();
    ui.menu_button("Acciones personalizadas", |ui| {
        for (i, name) in actions {
            if mi(ui, &name, true) {
                let (s, f) = (sha.clone(), file.clone());
                defer.push(Box::new(move |a| a.run_custom_action(i, s, f)));
            }
        }
    });
}

pub fn branch_menu(ui: &mut egui::Ui, name: &str, hash: &str, current: bool, defer: &mut Defer) {
    ui.label(widgets::small(name));
    ui.separator();
    let n = name.to_string();
    let h = hash.to_string();
    if mi(ui, "Cambiar a esta rama", !current) {
        let n = n.clone();
        defer.push(Box::new(move |a| a.checkout_branch(n)));
    }
    if mi(ui, "Merge en la rama actual…", !current) {
        let n = n.clone();
        defer.push(Box::new(move |a| a.open_merge_into(n.clone(), n)));
    }
    if mi(ui, "Rebase de la rama actual sobre esta…", !current) {
        let n = n.clone();
        defer.push(Box::new(move |a| a.rebase_onto(n.clone(), n)));
    }
    if mi(ui, "Comparar con la rama actual", !current) {
        let n = n.clone();
        defer.push(Box::new(move |a| a.open_compare("HEAD".into(), n.clone(), "HEAD".into(), n)));
    }
    ui.separator();
    if mi(ui, "Push…", true) {
        let n = n.clone();
        defer.push(Box::new(move |a| a.open_push(Some(n))));
    }
    if current && mi(ui, "Pull…", true) {
        defer.push(Box::new(|a| a.open_pull()));
    }
    if mi(ui, "Crear pull request…", true) {
        let n = n.clone();
        defer.push(Box::new(move |a| a.open_create_pr(Some(n))));
    }
    if mi(ui, "Nueva rama desde aquí…", true) {
        let h = h.clone();
        defer.push(Box::new(move |a| a.open_new_branch(Some(h))));
    }
    if mi(ui, "Renombrar…", true) {
        let n = n.clone();
        defer.push(Box::new(move |a| a.open_rename_branch(n)));
    }
    if mi(ui, "Copiar nombre", true) {
        ui.ctx().copy_text(n.clone());
    }
    ui.separator();
    if mi_danger(ui, "Eliminar…", !current) {
        defer.push(Box::new(move |a| a.open_delete_branch(n)));
    }
}

pub fn remote_branch_menu(ui: &mut egui::Ui, rb: &RemoteBranch, defer: &mut Defer) {
    ui.label(widgets::small(&rb.name));
    ui.separator();
    let rb = rb.clone();
    if mi(ui, "Checkout (crear rama local)…", true) {
        let (n, b) = (rb.name.clone(), rb.branch.clone());
        defer.push(Box::new(move |a| a.checkout_remote_branch(n, b)));
    }
    if mi(ui, "Merge en la rama actual…", true) {
        let n = rb.name.clone();
        defer.push(Box::new(move |a| a.open_merge_into(n.clone(), n)));
    }
    if mi(ui, "Rebase de la rama actual sobre esta…", true) {
        let n = rb.name.clone();
        defer.push(Box::new(move |a| a.rebase_onto(n.clone(), n)));
    }
    if mi(ui, "Nueva rama desde aquí…", true) {
        let h = rb.hash.clone();
        defer.push(Box::new(move |a| a.open_new_branch(Some(h))));
    }
    if mi(ui, "Copiar nombre", true) {
        ui.ctx().copy_text(rb.name.clone());
    }
    ui.separator();
    if mi_danger(ui, "Eliminar del remoto…", true) {
        defer.push(Box::new(move |a| {
            let msg = format!("¿Eliminar {} del remoto {}? Afecta a todas las personas que usan el repositorio.", rb.branch, rb.remote);
            let (r, b) = (rb.remote.clone(), rb.branch.clone());
            a.confirm("Eliminar rama remota", &msg, None, "Eliminar", true, move |a| a.delete_remote_branch(r, b));
        }));
    }
}

pub fn commit_file_menu(ui: &mut egui::Ui, f: &FileChange, hash: &str, base: &str, defer: &mut Defer) {
    ui.label(widgets::small(&f.path));
    ui.separator();
    let p = f.path.clone();
    if mi(ui, "Historial del archivo", true) {
        let p = p.clone();
        defer.push(Box::new(move |a| a.open_file_history(&p)));
    }
    if mi(ui, "Blame en este commit", f.status != "D") {
        let (p, h) = (p.clone(), hash.to_string());
        defer.push(Box::new(move |a| a.open_blame(&p, Some(h))));
    }
    if mi(ui, "Abrir en la herramienta de diff externa", true) {
        let (ff, b, h) = (f.clone(), base.to_string(), hash.to_string());
        defer.push(Box::new(move |a| a.open_difftool(&ff, false, Some((b, h)))));
    }
    if mi(ui, "Abrir archivo (versión actual)", f.status != "D") {
        let p = p.clone();
        defer.push(Box::new(move |a| {
            if let Some(r) = a.active_path() {
                let _ = open::that(r.join(&p));
            }
        }));
    }
    custom_actions_menu(ui, ActionScope::File, Some(hash.to_string()), Some(p.clone()), defer);
    if mi(ui, "Copiar ruta", true) {
        ui.ctx().copy_text(p);
    }
}

pub fn back_to_history(ui: &mut egui::Ui, defer: &mut Defer) {
    if widgets::icon_text_button(ui, Icon::ChevronRight, "Volver al historial", true).clicked() {
        defer.push(Box::new(|a| a.set_view(View::History)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo_state::{DiffMode, DiffModel, RepoTab};
    use crate::store::Store;
    use codesprout_core::CommitDetails;
    use egui::{CursorIcon, Event, PointerButton, Pos2};

    /// The history view with a commit chosen, without a window. The settings are only saved by
    /// `App::update`, which is not called.
    struct Screen {
        ctx: egui::Context,
        app: App,
        width: f32,
    }

    impl Screen {
        fn new(width: f32) -> Self {
            let ctx = egui::Context::default();
            let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()), Store::default());
            let file = FileChange::new("src/main.rs", "M", None);
            let mut t = RepoTab::new("repo".into());
            t.detail = Some(CommitDetails {
                hash: "7f2d7744".repeat(5),
                parents: vec!["6354d819".repeat(5)],
                author: "Nombre Apellido".into(),
                email: "una.direccion.de.correo.bastante.larga@example.com".into(),
                committer: "Nombre Apellido".into(),
                message: "Resumen del commit\n\nUna descripción con texto de sobra para ocupar varias líneas en la columna de la izquierda.".into(),
                files: vec![file.clone()],
                ..Default::default()
            });
            let diff = "diff --git a/src/main.rs b/src/main.rs\n--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,2 +1,3 @@\n uno\n+dos\n tres\n";
            t.detail_diff = Some(DiffModel::from_diff("k".into(), file, DiffMode::Commit, diff, false, false));
            app.tabs.push(t);
            Screen { ctx, app, width }
        }

        fn frame(&mut self, events: Vec<Event>) -> egui::FullOutput {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, vec2(self.width, 760.0))),
                events,
                ..Default::default()
            };
            let ctx = self.ctx.clone();
            ctx.run(input, |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| show(ui, &mut self.app, 0, &mut Vec::new()));
            })
        }

        /// Drags from one x to another, over the detail panel. Returns the cursor seen before pressing.
        fn drag(&mut self, from: f32, to: f32) -> CursorIcon {
            let at = |x| egui::pos2(x, 650.0);
            let button = |x, pressed| Event::PointerButton { pos: at(x), button: PointerButton::Primary, pressed, modifiers: Default::default() };
            self.frame(vec![Event::PointerMoved(at(from))]);
            let cursor = self.frame(vec![]).platform_output.cursor_icon;
            self.frame(vec![button(from, true)]);
            self.frame(vec![Event::PointerMoved(at(to))]);
            self.frame(vec![button(to, false)]);
            cursor
        }

        fn chosen(&self) -> Option<f32> {
            self.app.store.settings.detail_width
        }
    }

    #[test]
    fn the_detail_columns_fit_in_any_width() {
        // the same as always until the user drags the splitter
        assert_eq!(detail_left_width(1000.0, None), 360.0);
        assert_eq!(detail_left_width(2000.0, None), 460.0);
        assert_eq!(detail_left_width(1000.0, Some(700.0)), 700.0);
        // the diff keeps its minimum
        assert_eq!(detail_left_width(800.0, Some(700.0)), 540.0);
        // panes of a split screen where the two do not fit
        for total in [0.0, 220.0, 300.0, 520.0] {
            assert_eq!(detail_left_width(total, None), DETAIL_MIN);
            assert_eq!(detail_left_width(total, Some(700.0)), DETAIL_MIN);
        }
    }

    #[test]
    fn the_detail_columns_can_be_resized() {
        let mut s = Screen::new(1190.0);
        for _ in 0..3 {
            s.frame(vec![]);
        }
        let start = detail_left_width(1190.0, None);
        assert_eq!(s.chosen(), None);
        assert_eq!(s.drag(start + 2.0, start + 202.0), CursorIcon::ResizeHorizontal);
        assert_eq!(s.chosen(), Some(start + 200.0));
        // the splitter is now there, and it stops at the minimum of each side
        assert_eq!(s.drag(start + 202.0, 5.0), CursorIcon::ResizeHorizontal);
        assert_eq!(s.chosen(), Some(DETAIL_MIN));
        s.drag(DETAIL_MIN + 2.0, 1185.0);
        assert_eq!(s.chosen(), Some(1190.0 - DETAIL_MIN));
        // a narrower window fits it without forgetting what the user chose
        s.width = 600.0;
        for _ in 0..3 {
            s.frame(vec![]);
        }
        assert_eq!(s.chosen(), Some(1190.0 - DETAIL_MIN));
    }
}

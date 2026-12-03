//! Application dialogs and their actions.

use super::*;

impl App {
    pub(super) fn dialog_ui(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.dialog.take() else {
            return;
        };
        let mut action = None;
        let mut open = true;

        match &mut dialog {
            Dialog::Compare(comparison) => self.folder_comparison_ui(ctx, comparison, &mut open),
            Dialog::Delete {
                conn,
                side,
                paths,
                label,
            } => {
                egui::Window::new("Confirm delete")
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        ui.label(label.as_str());
                        ui.label(RichText::new("This cannot be undone.").small().weak());
                        for p in paths.iter().take(8) {
                            ui.monospace(p);
                        }
                        if paths.len() > 8 {
                            ui.label(format!("... and {} more", paths.len() - 8));
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Delete").clicked() {
                                action = Some(0);
                            }
                            if ui.button("Cancel").clicked() {
                                action = Some(1);
                            }
                        });
                    });
                if action == Some(0) {
                    self.confirm_delete(*conn, *side, paths.clone());
                }
            }
            Dialog::Input {
                conn,
                kind,
                value,
                error: err,
            } => {
                let mut text = value.clone();
                let error = err.clone();
                let title = match kind {
                    InputKind::NewFolder(_) => "New folder",
                    InputKind::Rename(_, _) => "Rename",
                };
                egui::Window::new(title)
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        ui.label("Name:");
                        let resp = ui.text_edit_singleline(&mut text);
                        if !error.is_empty() {
                            ui.colored_label(egui::Color32::RED, &error);
                        }
                        let enter =
                            resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        ui.horizontal(|ui| {
                            if ui.button("OK").clicked() || enter {
                                action = Some(0);
                            }
                            if ui.button("Cancel").clicked() {
                                action = Some(1);
                            }
                        });
                    });
                *value = text.clone();
                if action == Some(0) {
                    self.apply_input(*conn, kind, &text);
                }
            }
            Dialog::ImportOpenSsh { sites, warnings } => {
                let mut import = false;
                egui::Window::new("Import OpenSSH hosts")
                    .open(&mut open)
                    .collapsible(false)
                    .show(ctx, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(350.0)
                            .show(ui, |ui| {
                                for warning in warnings {
                                    ui.label(&*warning);
                                }
                                if sites.is_empty() {
                                    ui.label("No new host aliases to import.");
                                }
                                for (site, selected) in sites.iter_mut() {
                                    ui.horizontal(|ui| {
                                        ui.checkbox(selected, &site.name);
                                        ui.label(format!(
                                            "{}@{}:{}",
                                            site.user, site.host, site.port
                                        ));
                                        if let Some(jump) = &site.jump {
                                            ui.label(format!("via {}", jump.host));
                                        }
                                    });
                                }
                            });
                        if ui
                            .add_enabled(
                                sites.iter().any(|(_, selected)| *selected),
                                egui::Button::new("Import selected"),
                            )
                            .clicked()
                        {
                            import = true;
                        }
                    });
                if import {
                    let index = self.sites.len();
                    self.sites.extend(
                        sites
                            .drain(..)
                            .filter_map(|(site, selected)| selected.then_some(site)),
                    );
                    self.sites_sel = Some(index);
                    self.persist();
                    open = false;
                }
            }
            Dialog::DeleteSite(index) => {
                let name = self
                    .sites
                    .get(*index)
                    .map(|s| s.title().to_string())
                    .unwrap_or_default();
                egui::Window::new("Delete site")
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        ui.label(format!("Delete saved site \"{name}\"?"));
                        ui.horizontal(|ui| {
                            if ui.button("Delete").clicked() {
                                action = Some(0);
                            }
                            if ui.button("Cancel").clicked() {
                                action = Some(1);
                            }
                        });
                    });
                if action == Some(0) && *index < self.sites.len() {
                    let removed = self.sites[*index].name.clone();
                    self.sites.remove(*index);
                    for tab in &mut self.conns {
                        if tab.site_name == removed {
                            tab.site_index = None;
                        } else if let Some(si) = tab.site_index {
                            if si > *index {
                                tab.site_index = Some(si - 1);
                            }
                        }
                    }
                    self.sites_sel = None;
                    self.persist();
                }
            }
            Dialog::RenameTab(view, value) => {
                let mut text = value.clone();
                egui::Window::new("Rename tab")
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        let resp = ui.text_edit_singleline(&mut text);
                        let enter =
                            resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        ui.horizontal(|ui| {
                            if ui.button("OK").clicked() || enter {
                                action = Some(0);
                            }
                            if ui.button("Cancel").clicked() {
                                action = Some(1);
                            }
                        });
                    });
                *value = text.clone();
                if action == Some(0) && !text.trim().is_empty() {
                    match view {
                        View::Conn(i) => {
                            if *i < self.conns.len() {
                                self.conns[*i].title = text.trim().into();
                            }
                        }
                        View::Term(i) => {
                            if *i < self.terms.len() {
                                self.terms[*i].title = text.trim().into();
                            }
                        }
                        View::Sites => {}
                    }
                }
            }
            Dialog::Shortcuts => {
                egui::Window::new("Keyboard shortcuts")
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(true)
                    .show(ctx, |ui| {
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            for (key, what) in SHORTCUTS {
                                ui.horizontal(|ui| {
                                    ui.monospace(*key);
                                    ui.label(*what);
                                });
                            }
                        });
                    });
                if action.is_some() {
                    open = false;
                }
            }
            Dialog::Settings => self.settings_dialog(ctx, &mut open),
            Dialog::History => self.history_dialog(ctx, &mut open),
            Dialog::Restore(items) => {
                egui::Window::new("Restore sessions")
                    .open(&mut open)
                    .collapsible(false)
                    .show(ctx, |ui| {
                        ui.label(format!(
                            "Found {} saved session(s). Select sessions to restore:",
                            items.len()
                        ));
                        for item in items.iter_mut() {
                            let label =
                                format!("{}  {}", item.session.site_name, item.session.remote_dir);
                            ui.checkbox(&mut item.checked, label);
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Restore selected").clicked() {
                                action = Some(0);
                            }
                            if ui.button("Skip").clicked() {
                                action = Some(1);
                            }
                        });
                    });
                if let Some(choice) = action {
                    let selected: Vec<SavedSession> = items
                        .iter()
                        .filter(|i| i.checked)
                        .map(|i| i.session.clone())
                        .collect();
                    session::clear_sessions();
                    if choice == 0 {
                        self.restore_sessions(&selected, &[]);
                    }
                    self.restore_queue_connections();
                    self.save_queue();
                }
            }
            Dialog::CloseConfirm => {
                let (active, queued) = self.unfinished_transfers();
                let sessions = self.sessions_needing_exit_prompt();
                egui::Window::new("Quit sftpr?")
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        if active + queued > 0 {
                            ui.label(format!(
                                "{} transfer(s) are still unfinished ({active} active, {queued} queued).",
                                active + queued
                            ));
                            if queued > 0 {
                                ui.label("Queued transfers will be saved and restored next launch.");
                            }
                            if active > 0 {
                                ui.label("Active transfers will be saved and resumed from valid checkpoints next launch.");
                            }
                        }
                        if sessions > 0 {
                            ui.label(format!("{sessions} open SFTP session(s)."));
                            ui.label("Sessions will be saved for restore next launch.");
                        }
                        if active + queued == 0 && sessions == 0 {
                            ui.label("All transfers are finished.");
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Quit").clicked() {
                                self.save_state();
                                self.allow_close = true;
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                            if ui.button("Cancel").clicked() {
                                action = Some(1);
                            }
                        });
                    });
            }
            Dialog::About => {
                egui::Window::new("About sftpr")
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        ui.heading("sftpr");
                        ui.label(concat!("Version ", env!("CARGO_PKG_VERSION")));
                        ui.label("A Rust SFTP client in the spirit of the sftpplus Python client.");
                        ui.label("SSH/SFTP: russh + russh-sftp. GUI: egui.");
                        ui.label(
                            RichText::new(
                                "Supports SFTP browsing, transfers, SSH/local terminals, preview, \
                                 bookmarks, tree view, transfer history and session restore.",
                            )
                            .small()
                            .weak(),
                        );
                        if ui.button("Close").clicked() {
                            action = Some(1);
                        }
                    });
            }
        }

        if !open && matches!(dialog, Dialog::Restore(_)) {
            session::clear_sessions();
            self.restore_queue_connections();
        }
        if action.is_none() && open {
            self.dialog = Some(dialog);
        }
    }

    fn settings_dialog(&mut self, ctx: &egui::Context, open: &mut bool) {
        egui::Window::new("Settings")
            .open(open)
            .collapsible(false)
            .resizable(true)
            .default_width(520.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.heading("Behaviour");
                    let mut changed = false;
                    changed |= ui
                        .checkbox(
                            &mut self.prefs.confirm_exit,
                            "Confirm exit with open tabs/transfers",
                        )
                        .changed();
                    changed |= ui
                        .checkbox(
                            &mut self.prefs.clear_completed,
                            "Clear completed transfers automatically",
                        )
                        .changed();
                    changed |= ui
                        .checkbox(
                            &mut self.prefs.focus_transfers,
                            "Show transfers when they start",
                        )
                        .changed();
                    changed |= ui
                        .checkbox(
                            &mut self.prefs.follow_symlinks,
                            "Follow symlinks when listing",
                        )
                        .changed();
                    ui.horizontal(|ui| {
                        ui.label("Session restore");
                        egui::ComboBox::from_id_salt("session_restore")
                            .selected_text(&self.prefs.session_restore)
                            .show_ui(ui, |ui| {
                                for mode in ["ask", "always", "never"] {
                                    changed |= ui
                                        .selectable_value(
                                            &mut self.prefs.session_restore,
                                            mode.to_string(),
                                            mode,
                                        )
                                        .changed();
                                }
                            });
                    });
                    ui.horizontal(|ui| {
                        ui.label("Tree position");
                        egui::ComboBox::from_id_salt("tree_position")
                            .selected_text(&self.prefs.tree_position)
                            .show_ui(ui, |ui| {
                                for pos in ["above", "below"] {
                                    changed |= ui
                                        .selectable_value(
                                            &mut self.prefs.tree_position,
                                            pos.to_string(),
                                            pos,
                                        )
                                        .changed();
                                }
                            });
                    });
                    if ui
                        .add(
                            egui::DragValue::new(&mut self.prefs.max_concurrent)
                                .range(1..=16)
                                .prefix("Concurrent transfers: "),
                        )
                        .changed()
                    {
                        changed = true;
                    }

                    ui.separator();
                    ui.heading("Toolbar");
                    let mut toolbar = self.prefs.toolbar();
                    let mut toolbar_changed = false;
                    let mut remove = None;
                    let toolbar_len = toolbar.len();
                    for (i, item) in toolbar.iter_mut().enumerate() {
                        ui.horizontal(|ui| {
                            toolbar_changed |= ui.checkbox(&mut item.visible, "").changed();
                            let (label, _) = toolbar_label(&item.id);
                            ui.label(label);
                            if ui.small_button("Up").clicked() && i > 0 {
                                remove = Some((i, i - 1));
                            }
                            if ui.small_button("Down").clicked() && i + 1 < toolbar_len {
                                remove = Some((i, i + 1));
                            }
                        });
                    }
                    if let Some((a, b)) = remove {
                        toolbar.swap(a, b);
                        toolbar_changed = true;
                    }
                    if ui.button("Reset toolbar").clicked() {
                        toolbar = config::default_toolbar();
                        toolbar_changed = true;
                    }
                    if toolbar_changed {
                        self.prefs.toolbar = toolbar;
                        changed = true;
                    }

                    ui.separator();
                    ui.heading("Context menu items");
                    for (id, label) in MENU_ITEMS {
                        let mut visible = self.prefs.menu_visible(id);
                        if ui.checkbox(&mut visible, *label).changed() {
                            if visible {
                                self.prefs.hidden_menu.retain(|h| h != id);
                            } else if !self.prefs.hidden_menu.iter().any(|h| h == id) {
                                self.prefs.hidden_menu.push(id.to_string());
                            }
                            changed = true;
                        }
                    }
                    if changed {
                        self.persist();
                        self.pump();
                    }
                });
            });
    }
}

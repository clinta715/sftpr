//! File browser layout, navigation controls, and table actions.

use super::*;

impl App {
    pub(super) fn conn_ui(&mut self, ui: &mut egui::Ui, idx: usize) {
        self.hover_pane = None;
        let mut reconnect = false;
        {
            let tab = &self.conns[idx];
            ui.horizontal(|ui| {
                ui.label(RichText::new(&tab.account).strong());
                if tab.connecting {
                    ui.spinner();
                } else if tab.remote.is_none() && ui.button("Reconnect").clicked() {
                    reconnect = true;
                }
                ui.label(RichText::new(&tab.status).small().weak());
            });
        }

        if reconnect {
            self.reconnect(idx);
        }
        let mut action = None;
        let mut compare = false;
        let default_toolbar;
        let toolbar = if self.prefs.toolbar.is_empty() {
            default_toolbar = config::default_toolbar();
            default_toolbar.as_slice()
        } else {
            self.prefs.toolbar.as_slice()
        };
        ui.horizontal_wrapped(|ui| {
            for item in toolbar {
                if !item.visible {
                    continue;
                }
                let (label, tooltip) = toolbar_label(&item.id);
                if ui.button(label).on_hover_text(tooltip).clicked() {
                    action = Some(item.id.clone());
                }
            }
            if ui
                .add_enabled(
                    self.conns[idx].remote.is_some() && !self.conns[idx].remote_path.is_empty(),
                    egui::Button::new("Compare folders"),
                )
                .clicked()
            {
                compare = true;
            }
        });
        if compare {
            self.compare_folders(idx);
        }
        if let Some(id) = action {
            self.toolbar_action(idx, &id);
        }

        let preview = self.prefs.preview_visible;
        let local_visible = self.prefs.local_pane_visible;
        let reserved = if preview { 320.0 + 12.0 } else { 0.0 };
        let available = (ui.available_width() - reserved).max(240.0);
        let pane_w = if local_visible {
            ((available - 10.0) / 2.0).max(120.0)
        } else {
            available
        };
        let height = ui.available_height();
        ui.horizontal_top(|ui| {
            if local_visible {
                ui.allocate_ui_with_layout(
                    Vec2::new(pane_w, height),
                    Layout::top_down(Align::Min),
                    |ui| self.file_pane(ui, idx, Side::Local),
                );
                ui.separator();
            }
            let remote_w = if local_visible {
                pane_w
            } else {
                (available - 10.0).max(240.0)
            };
            ui.allocate_ui_with_layout(
                Vec2::new(remote_w, height),
                Layout::top_down(Align::Min),
                |ui| self.file_pane(ui, idx, Side::Remote),
            );
            if preview {
                ui.separator();
                ui.allocate_ui_with_layout(
                    Vec2::new(310.0, height),
                    Layout::top_down(Align::Min),
                    |ui| self.preview_ui(ui, idx),
                );
            }
        });

        let released = ui.input(|i| i.pointer.any_released());
        if released {
            if let (Some(drag), Some((conn, side))) = (self.drag.take(), self.hover_pane) {
                if drag.conn == conn && drag.side != side {
                    if drag.side == Side::Local {
                        if let Some(remote) = self.conns[idx].remote.clone() {
                            self.start_upload(idx, remote, &drag.names);
                        }
                    } else if let Some(remote) = self.conns[idx].remote.clone() {
                        self.start_download(idx, remote, &drag.names);
                    }
                }
            }
        }
    }

    fn file_pane(&mut self, ui: &mut egui::Ui, idx: usize, side: Side) {
        let tab = &mut self.conns[idx];
        let (title, path_key, tree_shown, enabled, loading) = match side {
            Side::Local => (
                "Local",
                "local_path",
                self.prefs.local_tree_visible,
                true,
                false,
            ),
            Side::Remote => (
                "Remote",
                "remote_path",
                self.prefs.remote_tree_visible,
                tab.remote.is_some(),
                tab.remote_loading,
            ),
        };
        let path_id = egui::Id::new((path_key, tab.id));
        let focus_path =
            ui.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::L)) && tab.focus == side;
        let mut up = false;
        let mut tree_toggle = false;
        let mut bookmark_action = None;
        let mut bookmark_remove = None;
        let mut navigate = None;
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(title).strong());
            up = ui.add_enabled(enabled, egui::Button::new("Up")).clicked();
            tree_toggle = ui
                .add_enabled(enabled, egui::SelectableLabel::new(tree_shown, "Tree"))
                .on_hover_text("Toggle directory tree")
                .clicked();
            ui.menu_button("Bookmarks", |ui| {
                if ui.button("Add current directory").clicked() {
                    bookmark_action = Some(None);
                    ui.close_menu();
                }
                if !tab.bookmarks.is_empty() {
                    if side == Side::Local {
                        ui.separator();
                    }
                    for bookmark in &tab.bookmarks {
                        let label = format!(
                            "{} {}",
                            if bookmark.remote { "[R]" } else { "[L]" },
                            bookmark.name
                        );
                        if ui.button(label).on_hover_text(&bookmark.path).clicked() {
                            bookmark_action = Some(Some(bookmark.path.clone()));
                            ui.close_menu();
                        }
                    }
                    ui.separator();
                    ui.menu_button("Remove bookmark", |ui| {
                        for bookmark in &tab.bookmarks {
                            if ui.button(&bookmark.name).clicked() {
                                bookmark_remove = Some(bookmark.path.clone());
                                ui.close_menu();
                            }
                        }
                    });
                }
            });
        });
        ui.horizontal(|ui| {
            ui.label("Path:");
            let path_edit = match side {
                Side::Local => &mut tab.local_path_edit,
                Side::Remote => &mut tab.remote_path_edit,
            };
            let response = ui.add_enabled(
                enabled,
                egui::TextEdit::singleline(path_edit)
                    .id(path_id)
                    .desired_width(f32::INFINITY),
            );
            if focus_path {
                response.request_focus();
            }
            if response.has_focus() {
                tab.focus = side;
            }
            if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                navigate = Some(path_edit.clone());
            }
            if loading {
                ui.spinner();
            }
        });

        self.filename_filter_ui(ui, idx, side);
        let tree_above = self.prefs.tree_position == "above";
        if tree_shown && tree_above {
            self.tree_ui(ui, idx, side);
        }
        let (out, hover) = self.table_ui(ui, idx, side);
        if hover {
            self.hover_pane = Some((self.conns[idx].id, side));
        }
        if tree_shown && !tree_above {
            self.tree_ui(ui, idx, side);
        }
        if let Some(name) = self.preview_target(&out) {
            self.start_preview(idx, side, &name);
        }
        self.apply_table_out(idx, side, out);

        if up {
            match side {
                Side::Local => {
                    let path = Path::new(&self.conns[idx].local_path);
                    self.navigate_local(idx, path.parent().unwrap_or(path).to_path_buf());
                }
                Side::Remote => {
                    let parent = remote::remote_parent(&self.conns[idx].remote_path);
                    self.navigate_remote(idx, parent);
                }
            }
        }
        if tree_toggle {
            match side {
                Side::Local => self.prefs.local_tree_visible = !tree_shown,
                Side::Remote => self.prefs.remote_tree_visible = !tree_shown,
            }
            self.persist();
            if !tree_shown {
                match side {
                    Side::Local => self.load_local_tree_root(idx),
                    Side::Remote => self.load_remote_tree_root(idx),
                }
            }
        }
        match bookmark_action {
            Some(None) => self.add_bookmark(idx, side),
            Some(Some(path)) => match side {
                Side::Local => self.navigate_local(idx, PathBuf::from(path)),
                Side::Remote => self.navigate_remote(idx, path),
            },
            None => {}
        }
        if let Some(path) = bookmark_remove {
            self.remove_bookmark(idx, &path);
        }
        if let Some(path) = navigate {
            match side {
                Side::Local => self.navigate_local(idx, expand_home(&path)),
                Side::Remote => self.navigate_remote(idx, path),
            }
        }
    }

    fn filename_filter_ui(&mut self, ui: &mut egui::Ui, idx: usize, side: Side) {
        let keyboard_available = self.dialog.is_none()
            && self.hostkey.is_none()
            && self.password_prompt.is_none()
            && self.file_editor.is_none();
        let tab = &mut self.conns[idx];
        let id = egui::Id::new(("filename_filter", tab.id, side == Side::Local));
        let active_side = if self.prefs.local_pane_visible {
            tab.focus
        } else {
            Side::Remote
        };
        let (filter, selected, anchor, label) = match side {
            Side::Local => (
                &mut tab.local_filter,
                &mut tab.local_sel,
                &mut tab.local_anchor,
                "Filter local filenames",
            ),
            Side::Remote => (
                &mut tab.remote_filter,
                &mut tab.remote_sel,
                &mut tab.remote_anchor,
                "Filter remote filenames",
            ),
        };
        let request_focus = keyboard_available
            && active_side == side
            && ui.input_mut(|input| input.consume_key(egui::Modifiers::CTRL, egui::Key::F));
        let escape = keyboard_available
            && filter.is_some()
            && (ui.memory(|memory| memory.has_focus(id))
                || (active_side == side && !ui.ctx().wants_keyboard_input()))
            && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if escape {
            *filter = None;
            ui.memory_mut(|memory| memory.surrender_focus(id));
        }
        ui.horizontal(|ui| {
            let mut focus = request_focus;
            if ui.small_button("Filter").on_hover_text(label).clicked() {
                if filter.take().is_some() {
                    ui.memory_mut(|memory| memory.surrender_focus(id));
                } else {
                    focus = true;
                }
                tab.focus = side;
            }
            if focus {
                filter.get_or_insert_with(String::new);
            }
            if let Some(text) = filter {
                let response = ui.add(
                    egui::TextEdit::singleline(text)
                        .id(id)
                        .hint_text(label)
                        .desired_width(f32::INFINITY),
                );
                if focus {
                    response.request_focus();
                }
                if focus || response.has_focus() {
                    tab.focus = side;
                }
                if response.changed() {
                    let needle = filter_needle(Some(text));
                    selected.retain(|name| filename_matches(name, &needle));
                    if anchor
                        .as_ref()
                        .is_some_and(|name| !filename_matches(name, &needle))
                    {
                        *anchor = None;
                    }
                }
            }
        });
    }

    fn table_ui(&mut self, ui: &mut egui::Ui, idx: usize, side: Side) -> (TableOut, bool) {
        let tab = &self.conns[idx];
        let (entries, selected, filter) = match side {
            Side::Local => (&tab.local_entries, &tab.local_sel, &tab.local_filter),
            Side::Remote => (&tab.remote_entries, &tab.remote_sel, &tab.remote_filter),
        };
        let needle = filter_needle(filter.as_deref());
        let empty = if side == Side::Remote && tab.remote.is_none() {
            "Not connected."
        } else if !needle.is_empty() && !entries.is_empty() {
            "No filenames match the filter."
        } else {
            "This folder is empty."
        };
        let out = entries_table(
            ui,
            entries,
            selected,
            &needle,
            empty,
            &tab.bookmarks,
            side,
            &self.prefs,
            tab.id,
            tab.sort_col,
            tab.sort_asc,
        );
        let hover = ui.rect_contains_pointer(ui.max_rect());
        (out, hover)
    }

    fn preview_target(&self, out: &TableOut) -> Option<String> {
        if !self.prefs.preview_visible {
            return None;
        }
        if let Some((name, _)) = &out.clicked {
            return Some(name.clone());
        }
        if let Some(name) = &out.double {
            return Some(name.clone());
        }
        None
    }

    pub(super) fn apply_table_out(&mut self, idx: usize, side: Side, out: TableOut) {
        let menu = out.menu;
        if let Some((name, mods)) = out.clicked {
            self.conns[idx].focus = side;
            let anchor = match side {
                Side::Local => self.conns[idx].local_anchor.clone(),
                Side::Remote => self.conns[idx].remote_anchor.clone(),
            };
            let range: Option<Vec<String>> = if mods == 2 {
                let tab = &self.conns[idx];
                let (entries, filter) = match side {
                    Side::Local => (&tab.local_entries, &tab.local_filter),
                    Side::Remote => (&tab.remote_entries, &tab.remote_filter),
                };
                anchor.and_then(|anchor| {
                    let a = entries.iter().position(|e| e.name == anchor)?;
                    let b = entries.iter().position(|e| e.name == name)?;
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    let needle = filter_needle(filter.as_deref());
                    Some(
                        entries[lo..=hi]
                            .iter()
                            .filter(|entry| filename_matches(&entry.name, &needle))
                            .map(|entry| entry.name.clone())
                            .collect(),
                    )
                })
            } else {
                None
            };
            let sel = match side {
                Side::Local => &mut self.conns[idx].local_sel,
                Side::Remote => &mut self.conns[idx].remote_sel,
            };
            if let Some(names) = range {
                sel.clear();
                sel.extend(names);
            } else if mods == 1 {
                if !sel.insert(name.clone()) {
                    sel.remove(&name);
                }
            } else {
                sel.clear();
                sel.insert(name.clone());
            }
            if mods != 2 {
                match side {
                    Side::Local => self.conns[idx].local_anchor = Some(name),
                    Side::Remote => self.conns[idx].remote_anchor = Some(name),
                }
            }
        }
        if let Some(name) = out.double {
            match side {
                Side::Local => {
                    let path = Path::new(&self.conns[idx].local_path).join(&name);
                    if path.is_dir() {
                        self.navigate_local(idx, path);
                    } else {
                        self.upload_selection(idx);
                    }
                }
                Side::Remote => {
                    let is_dir = self.conns[idx]
                        .remote_entries
                        .iter()
                        .find(|e| e.name == name)
                        .map(|e| e.is_dir)
                        .unwrap_or(false);
                    if is_dir {
                        let path = remote::remote_join(&self.conns[idx].remote_path, &name);
                        self.navigate_remote(idx, path);
                    } else {
                        self.download_selection(idx);
                    }
                }
            }
        }
        if let Some(col) = out.sorted {
            let tab = &mut self.conns[idx];
            if tab.sort_col == col {
                tab.sort_asc = !tab.sort_asc;
            } else {
                tab.sort_col = col;
                tab.sort_asc = true;
            }
            let (col, asc) = (tab.sort_col, tab.sort_asc);
            sort_entries(&mut tab.local_entries, col, asc);
            sort_entries(&mut tab.remote_entries, col, asc);
            self.prefs.sort_column = col;
            self.prefs.sort_ascending = asc;
            self.persist();
        }
        if let Some(name) = out.dragged {
            let names = {
                let sel = match side {
                    Side::Local => &self.conns[idx].local_sel,
                    Side::Remote => &self.conns[idx].remote_sel,
                };
                if sel.contains(&name) && sel.len() > 1 {
                    sel.iter().cloned().collect()
                } else {
                    vec![name]
                }
            };
            self.drag = Some(DragInfo {
                conn: self.conns[idx].id,
                side,
                names,
            });
        }
        if let Some((name, action, path)) = menu {
            match action {
                MenuAction::Open => {
                    if side == Side::Local {
                        let p = Path::new(&self.conns[idx].local_path).join(&name);
                        if p.is_dir() {
                            self.navigate_local(idx, p);
                        }
                    } else {
                        let path = remote::remote_join(&self.conns[idx].remote_path, &name);
                        self.navigate_remote(idx, path);
                    }
                }
                MenuAction::Upload => {
                    self.start_upload_idx(idx, &self.transfer_names(idx, side, &name))
                }
                MenuAction::Download => {
                    self.start_download_idx(idx, &self.transfer_names(idx, side, &name))
                }
                MenuAction::Rename => {
                    self.conns[idx].focus = side;
                    let sel = match side {
                        Side::Local => &mut self.conns[idx].local_sel,
                        Side::Remote => &mut self.conns[idx].remote_sel,
                    };
                    sel.clear();
                    sel.insert(name.clone());
                    self.rename_selection(idx);
                }
                MenuAction::Delete => {
                    self.conns[idx].focus = side;
                    let sel = match side {
                        Side::Local => &mut self.conns[idx].local_sel,
                        Side::Remote => &mut self.conns[idx].remote_sel,
                    };
                    sel.clear();
                    sel.insert(name.clone());
                    self.delete_selection(idx);
                }
                MenuAction::NewFolder => {
                    self.conns[idx].focus = side;
                    self.dialog = Some(Dialog::Input {
                        conn: self.conns[idx].id,
                        kind: InputKind::NewFolder(side),
                        value: "New folder".into(),
                        error: String::new(),
                    });
                }
                MenuAction::Refresh => match side {
                    Side::Local => self.refresh_local(idx),
                    Side::Remote => self.refresh_remote(idx),
                },
                MenuAction::AddBookmark => self.add_bookmark(idx, side),
                MenuAction::Goto => match side {
                    Side::Local => self.navigate_local(idx, PathBuf::from(path)),
                    Side::Remote => self.navigate_remote(idx, path),
                },
                MenuAction::View => {
                    self.conns[idx].focus = side;
                    let sel = match side {
                        Side::Local => &mut self.conns[idx].local_sel,
                        Side::Remote => &mut self.conns[idx].remote_sel,
                    };
                    sel.clear();
                    sel.insert(name.clone());
                    self.view_selection(idx);
                }
                MenuAction::CopyPath => {
                    let p = match side {
                        Side::Local => Path::new(&self.conns[idx].local_path)
                            .join(&name)
                            .to_string_lossy()
                            .into_owned(),
                        Side::Remote => remote::remote_join(&self.conns[idx].remote_path, &name),
                    };
                    self.pending_copy = Some(p);
                }
            }
        }
    }

    fn start_upload_idx(&mut self, idx: usize, names: &[String]) {
        if let Some(remote) = self.conns[idx].remote.clone() {
            self.start_upload(idx, remote, names);
        }
    }

    fn start_download_idx(&mut self, idx: usize, names: &[String]) {
        if let Some(remote) = self.conns[idx].remote.clone() {
            self.start_download(idx, remote, names);
        }
    }

    /// Row-menu transfer target: the whole selection when the clicked row is
    /// selected, in display order; otherwise just the clicked row.
    pub(super) fn transfer_names(&self, idx: usize, side: Side, clicked: &str) -> Vec<String> {
        let tab = &self.conns[idx];
        let (selected, entries) = match side {
            Side::Local => (&tab.local_sel, &tab.local_entries),
            Side::Remote => (&tab.remote_sel, &tab.remote_entries),
        };
        if !selected.contains(clicked) {
            return vec![clicked.to_string()];
        }
        entries
            .iter()
            .filter(|e| selected.contains(&e.name))
            .map(|e| e.name.clone())
            .collect()
    }

    pub(super) fn preview_current(&mut self, idx: usize) {
        let side = self.conns[idx].focus;
        let names = selected_names(&self.conns[idx], side);
        if names.len() == 1 {
            self.start_preview(idx, side, &names[0]);
        }
    }

    fn tree_ui(&mut self, ui: &mut egui::Ui, idx: usize, side: Side) {
        let root = tree_root(side == Side::Remote);
        let mut clicked = None;
        let mut load = Vec::new();
        let mut menu: Option<(String, TreeMenu)> = None;
        ui.allocate_ui(Vec2::new(ui.available_width(), 150.0), |ui| {
            egui::ScrollArea::vertical()
                .id_salt(("tree", self.conns[idx].id, side == Side::Remote))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let tree = match side {
                        Side::Local => &mut self.conns[idx].tree_local,
                        Side::Remote => &mut self.conns[idx].tree_remote,
                    };
                    tree_node(
                        ui,
                        tree,
                        &root,
                        &root,
                        0,
                        &mut clicked,
                        &mut load,
                        &mut menu,
                        &self.prefs,
                    );
                });
        });
        for path in load {
            match side {
                Side::Local => {
                    let follow = self.conn_follow_symlinks(idx);
                    if let Ok(dirs) =
                        list_local_dirs(Path::new(&path), self.prefs.show_hidden, follow)
                    {
                        self.conns[idx].tree_local.children.insert(path, dirs);
                    }
                }
                Side::Remote => self.load_remote_tree_path(idx, path),
            }
        }
        if let Some(path) = clicked {
            match side {
                Side::Local => self.navigate_local(idx, PathBuf::from(path)),
                Side::Remote => self.navigate_remote(idx, path),
            }
        }
        if let Some((path, action)) = menu {
            match action {
                TreeMenu::Refresh => match side {
                    Side::Local => {
                        self.conns[idx].tree_local.children.remove(&path);
                        let follow = self.conn_follow_symlinks(idx);
                        if let Ok(dirs) =
                            list_local_dirs(Path::new(&path), self.prefs.show_hidden, follow)
                        {
                            self.conns[idx].tree_local.children.insert(path, dirs);
                        }
                    }
                    Side::Remote => {
                        self.conns[idx].tree_remote.children.remove(&path);
                        self.load_remote_tree_path(idx, path);
                    }
                },
                TreeMenu::Download => {
                    if let Some(remote) = self.conns[idx].remote.clone() {
                        self.download_paths(idx, remote, vec![path]);
                    }
                }
                TreeMenu::Upload => {
                    if let Some(remote) = self.conns[idx].remote.clone() {
                        self.upload_paths(idx, remote, vec![PathBuf::from(path)]);
                    }
                }
                TreeMenu::Delete => {
                    self.dialog = Some(Dialog::Delete {
                        conn: self.conns[idx].id,
                        side,
                        paths: vec![path],
                        label: "Delete this directory?".into(),
                    });
                }
            }
        }
    }
}

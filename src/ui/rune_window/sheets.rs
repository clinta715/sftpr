//! Modal overlays for the Rune window.

use super::views::form_field;
use super::*;

/// The modal, centred over a scrim: a host-key decision or a refused login.
pub(super) fn sheet_overlay(s: &State, theme: &tok::Theme) -> El {
    let width = match s.sheet.as_ref().filter(|_| !s.confirm_quit) {
        Some(Sheet::Editor) => 680.0,
        Some(Sheet::Compare { .. }) => 580.0,
        _ => 480.0,
    };
    let mut card = rune::col()
        .key("sheet")
        .w(width)
        .gap(10.0)
        .px(18.0)
        .py(16.0)
        .radius(12.0)
        .fill(theme.card)
        .border(1.0, theme.card_border);
    if s.confirm_quit {
        card = card.child(
            rune::text("Quit sftpr?")
                .font(type_::TITLE)
                .color(theme.text),
        );
        if s.queue.iter().any(|row| !row.status.finished()) {
            card = card.child(
                rune::text(
                    "Quitting stops active transfers. Saved jobs can resume after reconnecting.",
                )
                .color(theme.text_secondary),
            );
        }
        if s.discovering_transfers() {
            card = card.child(
                rune::text("Files still being discovered will need to be queued again.")
                    .color(theme.text_secondary),
            );
        }
        return scrim(
            card.child(
                rune::row()
                    .w_full()
                    .gap(8.0)
                    .justify_end()
                    .child(button("quit-stay", "Keep working", theme, |s| {
                        s.confirm_quit = false
                    }))
                    .child(button_tx("quit-accept", "Quit", theme, |_, tx| tx.quit())),
            ),
        )
        .on_press(|_: &mut State| {});
    }
    match s.sheet.as_ref() {
        Some(Sheet::HostKey {
            host,
            fingerprint,
            changed,
            ..
        }) => {
            let (title, hint) = if *changed {
                (
                    "Host key changed",
                    "The saved key no longer matches this server. Connect anyway only if you know why it changed.",
                )
            } else {
                (
                    "Unknown host key",
                    "Trust this key to connect; it is saved to ~/.ssh/known_hosts.",
                )
            };
            card = card
                .child(rune::text(title).font(type_::TITLE).color(theme.text))
                .child(
                    rune::text(format!("{host} presented this key:")).color(theme.text_secondary),
                )
                .child(
                    rune::text(fingerprint.clone())
                        .font(TextStyle::new(12.0, 400.0).mono())
                        .color(theme.text),
                )
                .child(rune::text(hint).color(theme.text_secondary));
        }
        Some(Sheet::Password {
            host, user, error, ..
        }) => {
            card = card
                .child(
                    rune::text(format!("Sign in to {host}"))
                        .font(type_::TITLE)
                        .color(theme.text),
                )
                .child(rune::text(format!("{user}@{host}")).color(theme.text_secondary))
                .child(rune::text(error.clone()).color(theme.text_secondary))
                .child(
                    text_input(&s.password, type_::BODY)
                        .key("password")
                        .label("Password")
                        .placeholder("Password", theme.text_secondary)
                        .single_line()
                        .secure()
                        .w_full()
                        .h(28.0)
                        .on_edit(|s: &mut State| &mut s.password)
                        .on_submit(|s: &mut State, _tx: &mut Tx| s.submit_password()),
                );
        }
        Some(Sheet::Prompt {
            title, hint, error, ..
        }) => {
            card = card
                .child(
                    rune::text(title.clone())
                        .font(type_::TITLE)
                        .color(theme.text),
                )
                .child(rune::text(hint.clone()).color(theme.text_secondary))
                .child(rune::text(error.clone()).color(theme.text_secondary))
                .child(
                    text_input(&s.input, type_::BODY)
                        .key("prompt")
                        .label(title.clone())
                        .placeholder("Name", theme.text_secondary)
                        .single_line()
                        .w_full()
                        .h(28.0)
                        .on_edit(|s: &mut State| &mut s.input)
                        .on_submit(|s: &mut State, _tx: &mut Tx| s.submit_prompt()),
                );
        }
        Some(Sheet::Confirm { text, .. }) => {
            card = card
                .child(rune::text("Confirm").font(type_::TITLE).color(theme.text))
                .child(rune::text(text.clone()).color(theme.text));
        }
        Some(Sheet::Compare { comparison }) => {
            card = card
                .child(
                    rune::text("Compare folders")
                        .font(type_::TITLE)
                        .color(theme.text),
                )
                .child(rune::text(comparison.summary()).color(theme.text_secondary));
            if comparison.rows.is_empty() {
                card = card.child(rune::text("The two folders match.").color(theme.text_secondary));
            } else {
                let mut list = rune::col()
                    .key("compare-list")
                    .w_full()
                    .h(240.0)
                    .gap(2.0)
                    .scroll(ScrollSpec::default());
                for (i, item) in comparison.rows.iter().enumerate() {
                    let mark = if item.selected { "✓" } else { " " };
                    let mut row = rune::row()
                        .key(format!("compare-row-{i}"))
                        .w_full()
                        .h(26.0)
                        .px(8.0)
                        .radius(5.0)
                        .items_center()
                        .gap(8.0)
                        .on_press(move |s: &mut State| s.toggle_compare_row(i))
                        .child(rune::text(mark).w(14.0).color(theme.text))
                        .child(
                            rune::text(item.name.clone())
                                .color(theme.text)
                                .grow(1.0)
                                .truncate(),
                        )
                        .child(
                            rune::text(item.kind.label())
                                .w(82.0)
                                .color(theme.text_secondary),
                        )
                        .child(
                            rune::text(item.detail.clone())
                                .font(TextStyle::new(11.0, 400.0).mono())
                                .color(theme.text_secondary),
                        );
                    row = if item.selected {
                        row.fill(theme.control_off)
                    } else {
                        row.hover_fill(theme.hover)
                    };
                    list = list.child(row);
                }
                card = card.child(list);
            }
        }
        Some(Sheet::Conflict { id }) => {
            let transfer = s.queue.iter().find(|transfer| transfer.id == *id);
            let name = transfer
                .map(|transfer| transfer.job.display_name())
                .unwrap_or_default();
            let existing = transfer
                .and_then(|transfer| transfer.conflict.as_ref())
                .map(|conflict| size_label(conflict.destination.size))
                .unwrap_or_default();
            card = card
                .child(
                    rune::text("The destination already exists")
                        .font(type_::TITLE)
                        .color(theme.text),
                )
                .child(rune::text(name).color(theme.text))
                .child(
                    rune::text(format!("A file of {existing} is already there."))
                        .color(theme.text_secondary),
                )
                .child(
                    rune::text("Replace it, keep both files, or skip this one.")
                        .color(theme.text_secondary),
                );
        }
        Some(Sheet::SiteEditor) => {
            let title = if s.site_form.editing.is_some() {
                "Edit site"
            } else {
                "New site"
            };
            card = card
                .child(rune::text(title).font(type_::TITLE).color(theme.text))
                .child(form_field(
                    "Name",
                    text_input(&s.site_form.name, type_::BODY)
                        .key("site-name")
                        .label("Name")
                        .placeholder("Display name (optional)", theme.text_secondary)
                        .single_line()
                        .w_full()
                        .h(26.0)
                        .on_edit(|s: &mut State| &mut s.site_form.name)
                        .on_submit(|s: &mut State, _tx: &mut Tx| s.submit_site_editor()),
                    theme,
                ))
                .child(
                    rune::row()
                        .w_full()
                        .gap(8.0)
                        .child(
                            rune::col().grow(1.0).gap(2.0).child(form_field(
                                "Host",
                                text_input(&s.site_form.host, type_::BODY)
                                    .key("site-host")
                                    .label("Host")
                                    .placeholder("example.com", theme.text_secondary)
                                    .single_line()
                                    .w_full()
                                    .h(26.0)
                                    .on_edit(|s: &mut State| &mut s.site_form.host)
                                    .on_submit(|s: &mut State, _tx: &mut Tx| {
                                        s.submit_site_editor()
                                    }),
                                theme,
                            )),
                        )
                        .child(
                            rune::col().w(84.0).gap(2.0).child(form_field(
                                "Port",
                                text_input(&s.site_form.port, type_::BODY)
                                    .key("site-port")
                                    .label("Port")
                                    .placeholder("22", theme.text_secondary)
                                    .single_line()
                                    .w_full()
                                    .h(26.0)
                                    .on_edit(|s: &mut State| &mut s.site_form.port)
                                    .on_submit(|s: &mut State, _tx: &mut Tx| {
                                        s.submit_site_editor()
                                    }),
                                theme,
                            )),
                        ),
                )
                .child(form_field(
                    "User",
                    text_input(&s.site_form.user, type_::BODY)
                        .key("site-user")
                        .label("User")
                        .placeholder("username", theme.text_secondary)
                        .single_line()
                        .w_full()
                        .h(26.0)
                        .on_edit(|s: &mut State| &mut s.site_form.user)
                        .on_submit(|s: &mut State, _tx: &mut Tx| s.submit_site_editor()),
                    theme,
                ))
                .child(form_field(
                    "Password",
                    text_input(&s.site_form.password, type_::BODY)
                        .key("site-password")
                        .label("Password")
                        .placeholder("Optional (prompted on sign-in)", theme.text_secondary)
                        .single_line()
                        .secure()
                        .w_full()
                        .h(26.0)
                        .on_edit(|s: &mut State| &mut s.site_form.password)
                        .on_submit(|s: &mut State, _tx: &mut Tx| s.submit_site_editor()),
                    theme,
                ))
                .child(form_field(
                    "Private key path",
                    text_input(&s.site_form.key_path, type_::BODY)
                        .key("site-key")
                        .label("Private key path")
                        .placeholder("~/.ssh/id_ed25519 (optional)", theme.text_secondary)
                        .single_line()
                        .w_full()
                        .h(26.0)
                        .on_edit(|s: &mut State| &mut s.site_form.key_path)
                        .on_submit(|s: &mut State, _tx: &mut Tx| s.submit_site_editor()),
                    theme,
                ))
                .child(form_field(
                    "Remote folder",
                    text_input(&s.site_form.remote_dir, type_::BODY)
                        .key("site-remote-dir")
                        .label("Remote folder")
                        .placeholder("Default home folder", theme.text_secondary)
                        .single_line()
                        .w_full()
                        .h(26.0)
                        .on_edit(|s: &mut State| &mut s.site_form.remote_dir)
                        .on_submit(|s: &mut State, _tx: &mut Tx| s.submit_site_editor()),
                    theme,
                ))
                .child(form_field(
                    "Local folder",
                    text_input(&s.site_form.local_dir, type_::BODY)
                        .key("site-local-dir")
                        .label("Local folder")
                        .placeholder("Default home folder", theme.text_secondary)
                        .single_line()
                        .w_full()
                        .h(26.0)
                        .on_edit(|s: &mut State| &mut s.site_form.local_dir)
                        .on_submit(|s: &mut State, _tx: &mut Tx| s.submit_site_editor()),
                    theme,
                ))
                .child(
                    rune::row()
                        .w_full()
                        .gap(8.0)
                        .child(button(
                            "site-agent",
                            if s.site_form.use_agent {
                                "✓ SSH agent"
                            } else {
                                "SSH agent off"
                            },
                            theme,
                            |s: &mut State| s.site_form.use_agent = !s.site_form.use_agent,
                        ))
                        .child(button(
                            "site-symlinks",
                            if s.site_form.follow_symlinks {
                                "✓ Follow symlinks"
                            } else {
                                "Follow symlinks off"
                            },
                            theme,
                            |s: &mut State| {
                                s.site_form.follow_symlinks = !s.site_form.follow_symlinks
                            },
                        )),
                );
            if !s.site_form.error.is_empty() {
                card =
                    card.child(rune::text(s.site_form.error.clone()).color(theme.text_secondary));
            }
        }
        Some(Sheet::ImportOpenSsh { sites, warnings }) => {
            card = card.child(
                rune::text("Import OpenSSH config")
                    .font(type_::TITLE)
                    .color(theme.text),
            );
            if sites.is_empty() {
                card = card.child(
                    rune::text("No new host aliases found in ~/.ssh/config.")
                        .color(theme.text_secondary),
                );
            } else {
                let mut list = rune::col()
                    .key("import-list")
                    .w_full()
                    .h(220.0)
                    .gap(2.0)
                    .scroll(ScrollSpec::default());
                for (i, (site, checked)) in sites.iter().enumerate() {
                    let mark = if *checked { "✓" } else { " " };
                    let target = format!("{}@{}:{}", site.user, site.host, site.port);
                    let mut row = rune::row()
                        .key(format!("import-site-{i}"))
                        .w_full()
                        .h(26.0)
                        .px(8.0)
                        .radius(5.0)
                        .items_center()
                        .gap(8.0)
                        .on_press(move |s: &mut State| s.toggle_import_site(i))
                        .child(rune::text(mark).w(14.0).color(theme.text))
                        .child(
                            rune::text(site.title().to_string())
                                .color(theme.text)
                                .w(140.0)
                                .truncate(),
                        )
                        .child(rune::text(target).color(theme.text_secondary).truncate());
                    row = if *checked {
                        row.fill(theme.control_off)
                    } else {
                        row.hover_fill(theme.hover)
                    };
                    list = list.child(row);
                }
                card = card.child(list);
            }
            if !warnings.is_empty() {
                let note = warnings
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n");
                card = card.child(
                    rune::text(note)
                        .font(TextStyle::new(11.0, 400.0).mono())
                        .color(theme.text_secondary),
                );
            }
        }
        Some(Sheet::Settings) => {
            card = card
                .child(rune::text("Settings").font(type_::TITLE).color(theme.text))
                .child(
                    rune::row()
                        .w_full()
                        .items_center()
                        .gap(8.0)
                        .child(
                            rune::text(format!(
                                "Concurrent transfers: {}",
                                s.prefs.max_concurrent.max(1)
                            ))
                            .color(theme.text)
                            .grow(1.0),
                        )
                        .child(button("pref-conc-down", "−", theme, |s: &mut State| {
                            s.adjust_max_concurrent(-1)
                        }))
                        .child(button("pref-conc-up", "+", theme, |s: &mut State| {
                            s.adjust_max_concurrent(1)
                        })),
                )
                .child(button(
                    "pref-overwrite",
                    if s.prefs.overwrite {
                        "✓ Overwrite existing files without asking"
                    } else {
                        "Ask before overwriting existing files"
                    },
                    theme,
                    |s: &mut State| {
                        s.prefs.overwrite = !s.prefs.overwrite;
                        s.save_prefs();
                    },
                ))
                .child(button(
                    "pref-hidden",
                    if s.prefs.show_hidden {
                        "✓ Show hidden files by default"
                    } else {
                        "Hide dotfiles by default"
                    },
                    theme,
                    |s: &mut State| {
                        s.prefs.show_hidden = !s.prefs.show_hidden;
                        s.show_hidden = s.prefs.show_hidden;
                        s.save_prefs();
                        s.refresh_local();
                        s.reload_remote();
                    },
                ))
                .child(button(
                    "pref-clear-uploads",
                    if s.prefs.clear_completed {
                        "✓ Auto-clear completed uploads"
                    } else {
                        "Keep completed uploads in queue"
                    },
                    theme,
                    |s: &mut State| {
                        s.prefs.clear_completed = !s.prefs.clear_completed;
                        s.save_prefs();
                    },
                ))
                .child(button(
                    "pref-symlinks",
                    if s.prefs.follow_symlinks {
                        "✓ Follow symlinks by default"
                    } else {
                        "Do not follow symlinks by default"
                    },
                    theme,
                    |s: &mut State| {
                        s.prefs.follow_symlinks = !s.prefs.follow_symlinks;
                        s.save_prefs();
                    },
                ));
        }
        Some(Sheet::History { entries }) => {
            card = card.child(
                rune::text(format!("Transfer history ({})", entries.len()))
                    .font(type_::TITLE)
                    .color(theme.text),
            );
            if entries.is_empty() {
                card =
                    card.child(rune::text("No transfers logged yet.").color(theme.text_secondary));
            } else {
                let mut list = rune::col()
                    .key("history-list")
                    .w_full()
                    .h(260.0)
                    .gap(4.0)
                    .scroll(ScrollSpec::default());
                for (i, entry) in entries.iter().take(50).enumerate() {
                    let arrow = if entry.direction == "upload" {
                        "↑"
                    } else {
                        "↓"
                    };
                    let name = if entry.direction == "upload" {
                        remote::base_name(&entry.source_path)
                    } else {
                        remote::base_name(&entry.destination_path)
                    };
                    let detail = match &entry.error_message {
                        Some(err) if !err.is_empty() => format!("{} · {err}", entry.status),
                        _ => format!("{} · {}", entry.status, size_label(entry.file_size)),
                    };
                    list = list.child(
                        rune::row()
                            .key(format!("history-row-{i}"))
                            .w_full()
                            .items_center()
                            .gap(8.0)
                            .child(rune::text(arrow).w(14.0).color(theme.text_secondary))
                            .child(rune::text(name).color(theme.text).grow(1.0).truncate())
                            .child(rune::text(detail).color(theme.text_secondary).truncate()),
                    );
                }
                card = card.child(list);
            }
        }
        Some(Sheet::Editor) => {
            let side = match s.editor.side {
                Some(Side::Local) => "Local",
                Some(Side::Remote) => "Remote",
                None => "",
            };
            let dirty = if s.editor.is_dirty() { " •" } else { "" };
            card = card
                .child(
                    rune::text(format!("{}{dirty}", remote::base_name(&s.editor.path)))
                        .font(type_::TITLE)
                        .color(theme.text),
                )
                .child(
                    rune::text(format!("{side} · {}", s.editor.path))
                        .color(theme.text_secondary)
                        .truncate(),
                );
            if s.editor.saving {
                card = card.child(rune::text("Saving…").color(theme.text_secondary));
            } else if s.editor.loading {
                card = card.child(rune::text("Loading…").color(theme.text_secondary));
            } else if s.editor.binary {
                card = card.child(
                    rune::text("Binary file cannot be edited as text.").color(theme.text_secondary),
                );
            } else if s.editor.truncated {
                card = card.child(
                    rune::text(format!(
                        "File exceeds {} KB edit limit (read-only).",
                        EDIT_LIMIT / 1024
                    ))
                    .color(theme.text_secondary),
                );
            } else if s.editor.loaded {
                card = card.child(
                    text_input(&s.editor.text, TextStyle::new(12.0, 400.0).mono())
                        .key("editor-text")
                        .label("File contents")
                        .placeholder("(empty file)", theme.text_secondary)
                        .w_full()
                        .h(340.0)
                        .on_edit(|s: &mut State| &mut s.editor.text),
                );
            }
            if !s.editor.error.is_empty() {
                card = card.child(rune::text(s.editor.error.clone()).color(theme.text_secondary));
            }
        }
        Some(Sheet::Bookmarks) => {
            card = card.child(rune::text("Bookmarks").font(type_::TITLE).color(theme.text));
            let bookmarks = s
                .tab()
                .map(|tab| tab.site.bookmarks.as_slice())
                .unwrap_or(&[]);
            if bookmarks.is_empty() {
                card = card.child(
                    rune::text("No bookmarks for this site yet.").color(theme.text_secondary),
                );
            } else {
                let mut list = rune::col()
                    .key("bookmarks-list")
                    .w_full()
                    .h(220.0)
                    .gap(4.0)
                    .scroll(ScrollSpec::default());
                for (i, bm) in bookmarks.iter().enumerate() {
                    let kind = if bm.remote { "Remote" } else { "Local" };
                    list = list.child(
                        rune::row()
                            .key(format!("bookmark-row-{i}"))
                            .w_full()
                            .h(28.0)
                            .px(8.0)
                            .radius(5.0)
                            .items_center()
                            .gap(8.0)
                            .hover_fill(theme.hover)
                            .on_press(move |s: &mut State| s.goto_bookmark(i))
                            .child(rune::text(kind).w(52.0).color(theme.text_secondary))
                            .child(
                                rune::text(bm.name.clone())
                                    .w(110.0)
                                    .color(theme.text)
                                    .truncate(),
                            )
                            .child(
                                rune::text(bm.path.clone())
                                    .color(theme.text_secondary)
                                    .grow(1.0)
                                    .truncate(),
                            )
                            .child(button(
                                format!("bookmark-del-{i}"),
                                "×",
                                theme,
                                move |s: &mut State| s.remove_bookmark(i),
                            )),
                    );
                }
                card = card.child(list);
            }
        }
        Some(Sheet::Shortcuts) => {
            let lines = [
                "Tab             Switch active pane (Local / Remote)",
                "↑ / ↓           Move selection",
                "Shift + ↑ / ↓   Extend marked selection",
                "Ctrl/Cmd+Click  Toggle mark on a row",
                "Shift + Click   Mark range from selection",
                "Ctrl/Cmd + A    Mark all visible rows",
                "Enter           Open folder / transfer file / connect site",
                "Backspace       Go up one folder",
                "F2              Rename selected item",
                "F7              New folder",
                "Delete          Delete selected / marked items",
                "Ctrl/Cmd + P    Toggle file preview pane",
                "Ctrl/Cmd + W    Close active tab",
                "F1              Show keyboard shortcuts",
                "Escape          Close modal / blur input / disconnect",
            ]
            .join("\n");
            card = card
                .child(
                    rune::text("Keyboard shortcuts")
                        .font(type_::TITLE)
                        .color(theme.text),
                )
                .child(
                    rune::text(lines)
                        .font(TextStyle::new(12.0, 400.0).mono())
                        .color(theme.text_secondary),
                );
        }
        Some(Sheet::Restore { items }) => {
            card = card
                .child(
                    rune::text("Restore previous session")
                        .font(type_::TITLE)
                        .color(theme.text),
                )
                .child(
                    rune::text("Select the connections to reopen from your last session.")
                        .color(theme.text_secondary),
                );
            let mut list = rune::col()
                .key("restore-list")
                .w_full()
                .h(200.0)
                .gap(4.0)
                .scroll(ScrollSpec::default());
            for (i, (saved, checked)) in items.iter().enumerate() {
                let mark = if *checked { "✓" } else { " " };
                let label = if saved.title.is_empty() {
                    saved.site_name.clone()
                } else {
                    saved.title.clone()
                };
                let mut row = rune::row()
                    .key(format!("restore-row-{i}"))
                    .w_full()
                    .h(26.0)
                    .px(8.0)
                    .radius(5.0)
                    .items_center()
                    .gap(8.0)
                    .on_press(move |s: &mut State| s.toggle_restore_item(i))
                    .child(rune::text(mark).w(14.0).color(theme.text))
                    .child(rune::text(label).w(120.0).color(theme.text).truncate())
                    .child(
                        rune::text(saved.remote_dir.clone())
                            .color(theme.text_secondary)
                            .grow(1.0)
                            .truncate(),
                    );
                row = if *checked {
                    row.fill(theme.control_off)
                } else {
                    row.hover_fill(theme.hover)
                };
                list = list.child(row);
            }
            card = card.child(list);
        }
        None => {}
    }
    let mut buttons = rune::row().w_full().gap(8.0).justify_end();
    match s.sheet {
        Some(Sheet::Conflict { id }) => {
            buttons = rune::col()
                .w_full()
                .gap(6.0)
                .child(
                    rune::row()
                        .w_full()
                        .gap(8.0)
                        .justify_end()
                        .child(button("sheet-skip", "Skip", theme, move |s: &mut State| {
                            s.resolve(id, Choice::Skip)
                        }))
                        .child(button(
                            "sheet-keep",
                            "Keep both",
                            theme,
                            move |s: &mut State| s.resolve(id, Choice::KeepBoth),
                        ))
                        .child(button(
                            "sheet-replace",
                            "Replace",
                            theme,
                            move |s: &mut State| s.resolve(id, Choice::Replace),
                        )),
                )
                .child(
                    rune::row()
                        .w_full()
                        .gap(8.0)
                        .justify_end()
                        .child(button(
                            "sheet-skip-batch",
                            "Skip all in batch",
                            theme,
                            move |s: &mut State| s.resolve_batch(id, Choice::Skip),
                        ))
                        .child(button(
                            "sheet-keep-batch",
                            "Keep all",
                            theme,
                            move |s: &mut State| s.resolve_batch(id, Choice::KeepBoth),
                        ))
                        .child(button(
                            "sheet-replace-batch",
                            "Replace all",
                            theme,
                            move |s: &mut State| s.resolve_batch(id, Choice::Replace),
                        )),
                );
        }
        Some(Sheet::HostKey { .. }) => {
            buttons = buttons
                .child(button("sheet-cancel", "Cancel", theme, |s: &mut State| {
                    s.dismiss_sheet()
                }))
                .child(button(
                    "sheet-accept",
                    "Trust and connect",
                    theme,
                    |s: &mut State| s.answer_host_key(true),
                ));
        }
        Some(Sheet::Prompt { .. }) => {
            let accept = match &s.sheet {
                Some(Sheet::Prompt { title, .. }) if title == "Rename" => "Rename",
                _ => "Create",
            };
            buttons = buttons
                .child(button("sheet-cancel", "Cancel", theme, |s: &mut State| {
                    s.dismiss_sheet()
                }))
                .child(button("sheet-accept", accept, theme, |s: &mut State| {
                    s.submit_prompt()
                }));
        }
        Some(Sheet::Confirm { .. }) => {
            buttons = buttons
                .child(button("sheet-cancel", "Cancel", theme, |s: &mut State| {
                    s.dismiss_sheet()
                }))
                .child(button("sheet-accept", "Delete", theme, |s: &mut State| {
                    s.submit_confirm()
                }));
        }
        Some(Sheet::Compare { ref comparison }) => {
            if !comparison.rows.is_empty() {
                let all_checked = comparison.rows.iter().all(|r| r.selected);
                buttons = buttons.child(button(
                    "sheet-compare-toggle-all",
                    if all_checked {
                        "Select none"
                    } else {
                        "Select all"
                    },
                    theme,
                    move |s: &mut State| s.set_all_compare_rows(!all_checked),
                ));
            }
            buttons = buttons
                .child(button("sheet-close", "Close", theme, |s: &mut State| {
                    s.dismiss_sheet()
                }))
                .child(button(
                    "sheet-upload-missing",
                    "Upload selected",
                    theme,
                    |s: &mut State| s.sync_to_remote(),
                ))
                .child(button(
                    "sheet-download-missing",
                    "Download selected",
                    theme,
                    |s: &mut State| s.sync_to_local(),
                ));
        }
        Some(Sheet::SiteEditor) => {
            buttons = buttons
                .child(button("sheet-cancel", "Cancel", theme, |s: &mut State| {
                    s.dismiss_sheet()
                }))
                .child(button("sheet-accept", "Save", theme, |s: &mut State| {
                    s.submit_site_editor()
                }));
        }
        Some(Sheet::ImportOpenSsh { ref sites, .. }) => {
            if !sites.is_empty() {
                let all_checked = sites.iter().all(|(_, checked)| *checked);
                buttons = buttons.child(button(
                    "sheet-toggle-all",
                    if all_checked {
                        "Select none"
                    } else {
                        "Select all"
                    },
                    theme,
                    move |s: &mut State| s.set_all_import_sites(!all_checked),
                ));
            }
            buttons = buttons
                .child(button("sheet-cancel", "Cancel", theme, |s: &mut State| {
                    s.dismiss_sheet()
                }))
                .child(button(
                    "sheet-accept",
                    "Import selected",
                    theme,
                    |s: &mut State| s.submit_import_openssh(),
                ));
        }
        Some(Sheet::Settings) => {
            buttons = buttons.child(button("sheet-close", "Done", theme, |s: &mut State| {
                s.dismiss_sheet()
            }));
        }
        Some(Sheet::History { ref entries }) => {
            if !entries.is_empty() {
                buttons = buttons
                    .child(button(
                        "sheet-export-csv",
                        "Export CSV",
                        theme,
                        |s: &mut State| s.export_history("csv"),
                    ))
                    .child(button(
                        "sheet-export-json",
                        "Export JSON",
                        theme,
                        |s: &mut State| s.export_history("json"),
                    ))
                    .child(button(
                        "sheet-clear-history",
                        "Clear history",
                        theme,
                        |s: &mut State| s.clear_history(),
                    ));
            }
            buttons = buttons.child(button("sheet-close", "Close", theme, |s: &mut State| {
                s.dismiss_sheet()
            }));
        }
        Some(Sheet::Editor) => {
            if s.editor.confirm_discard {
                buttons = buttons.child(button(
                    "sheet-discard",
                    "Discard",
                    theme,
                    |s: &mut State| s.close_editor(true),
                ));
            }
            if !s.editor.saving {
                buttons = buttons.child(button("sheet-cancel", "Close", theme, |s: &mut State| {
                    s.close_editor(false)
                }));
            }
            if s.editor.can_save() {
                buttons = buttons.child(button("sheet-accept", "Save", theme, |s: &mut State| {
                    s.save_editor()
                }));
            }
        }
        Some(Sheet::Bookmarks) => {
            buttons = buttons
                .child(button(
                    "bm-add-local",
                    "Bookmark Local",
                    theme,
                    |s: &mut State| s.add_bookmark(Side::Local),
                ))
                .child(button(
                    "bm-add-remote",
                    "Bookmark Remote",
                    theme,
                    |s: &mut State| s.add_bookmark(Side::Remote),
                ))
                .child(button("sheet-close", "Close", theme, |s: &mut State| {
                    s.dismiss_sheet()
                }));
        }
        Some(Sheet::Shortcuts) => {
            buttons = buttons.child(button("sheet-close", "Close", theme, |s: &mut State| {
                s.dismiss_sheet()
            }));
        }
        Some(Sheet::Restore { .. }) => {
            buttons = buttons
                .child(button("sheet-cancel", "Dismiss", theme, |s: &mut State| {
                    s.dismiss_sheet()
                }))
                .child(button(
                    "sheet-accept",
                    "Restore selected",
                    theme,
                    |s: &mut State| s.submit_restore(),
                ));
        }
        _ => {
            buttons = buttons
                .child(button("sheet-cancel", "Cancel", theme, |s: &mut State| {
                    s.dismiss_sheet()
                }))
                .child(button("sheet-accept", "Sign in", theme, |s: &mut State| {
                    s.submit_password()
                }));
        }
    }
    scrim(card.child(buttons))
}

fn scrim(card: El) -> El {
    rune::col()
        .key("scrim")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .fill(rune::Color::BLACK.alpha(0.35))
        .child(card)
}

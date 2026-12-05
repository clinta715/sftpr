//! Main layout panels (header, tab bar, panes, terminal, preview, footer).

use super::*;

/// The open shell: its status and everything it printed, scrolled to the bottom.
pub(super) fn terminal_panel(s: &State, theme: &tok::Theme) -> El {
    let Some(shell) = &s.term else {
        return rune::el();
    };
    let mut head = rune::row()
        .key("terminal-head")
        .w_full()
        .items_center()
        .gap(10.0)
        .child(
            rune::text(shell.title.clone())
                .font(type_::TITLE)
                .color(theme.text),
        )
        .child(rune::text(shell.status.clone()).color(theme.text_secondary))
        .child(rune::el().grow(1.0));
    head = head
        .child(button(
            "term-back",
            "Back to files",
            theme,
            |s: &mut State| s.show_term = false,
        ))
        .child(button(
            "term-close",
            "Close shell",
            theme,
            |s: &mut State| s.close_terminal(),
        ));
    // The decoder already drops escape sequences and carriage returns; the panel reads the
    // tail of what is left, so a long session never lays out its whole scrollback.
    let text = if shell.output.is_empty() {
        "(nothing printed yet)".to_string()
    } else {
        let tail: Vec<&str> = shell.output.lines().rev().take(400).collect();
        tail.into_iter().rev().collect::<Vec<_>>().join(
            "
",
        )
    };
    rune::col()
        .key("terminal")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(6.0)
        .child(head)
        .child(
            rune::col()
                .key("terminal-text")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::stick_bottom())
                .child(
                    rune::text(text)
                        .font(TextStyle::new(12.0, 400.0).mono())
                        .color(theme.text),
                ),
        )
}

/// The selected file's opening lines, under the panes.
pub(super) fn preview_panel(s: &State, theme: &tok::Theme) -> El {
    let preview = &s.preview;
    if preview.side.is_none() {
        return rune::el();
    }
    let side = match preview.side {
        Some(Side::Local) => "Local",
        Some(Side::Remote) => "Remote",
        None => "",
    };
    let note = if !preview.error.is_empty() {
        preview.error.clone()
    } else if preview.loading {
        "Loading…".to_string()
    } else if preview.binary {
        "Binary file: no preview".to_string()
    } else if preview.text.is_empty() {
        "(empty)".to_string()
    } else {
        preview.text.clone()
    };
    let shown = if preview.binary || preview.loading {
        String::new()
    } else if preview.truncated {
        format!("first {} KB", PREVIEW_LIMIT / 1024)
    } else {
        String::new()
    };
    rune::col()
        .key("preview")
        .w_full()
        .gap(4.0)
        .child(
            rune::row()
                .key("preview-head")
                .w_full()
                .items_center()
                .gap(8.0)
                .child(rune::text(format!("Preview · {side}")).color(theme.text_secondary))
                .child(
                    rune::text(preview.path.clone())
                        .color(theme.text_secondary)
                        .grow(1.0)
                        .truncate(),
                )
                .child(rune::text(shown).color(theme.text_secondary)),
        )
        .child(
            rune::col()
                .key("preview-text")
                .w_full()
                .h(140.0)
                .scroll_xy()
                .child(
                    rune::text(note)
                        .font(TextStyle::new(12.0, 400.0).mono())
                        .color(theme.text_secondary),
                ),
        )
}

pub(super) fn tab_bar(s: &State, theme: &tok::Theme) -> El {
    let mut bar = rune::row().key("tab-bar").w_full().items_center().gap(6.0);
    let sites_active = s.active_tab.is_none() && !s.show_term;
    let mut sites_btn = rune::row()
        .key("tab-sites")
        .h(26.0)
        .px(10.0)
        .radius(6.0)
        .items_center()
        .border(1.0, theme.card_border)
        .on_press(|s: &mut State| s.select_tab(None))
        .child(rune::text("Saved sites").color(if sites_active {
            theme.text
        } else {
            theme.text_secondary
        }));
    sites_btn = if sites_active {
        sites_btn.fill(theme.control_off)
    } else {
        sites_btn.fill(theme.card).hover_fill(theme.hover)
    };
    bar = bar.child(sites_btn);

    for (i, tab) in s.tabs.iter().enumerate() {
        let active = s.active_tab == Some(i) && !s.show_term;
        let label = if tab.remote.is_none() {
            format!("{}…", tab.site.title())
        } else {
            tab.site.title().to_string()
        };
        let mut pill = rune::row()
            .key(format!("tab-{i}"))
            .h(26.0)
            .px(10.0)
            .radius(6.0)
            .items_center()
            .gap(6.0)
            .border(1.0, theme.card_border)
            .on_press(move |s: &mut State| s.select_tab(Some(i)))
            .child(
                rune::text(label)
                    .color(if active {
                        theme.text
                    } else {
                        theme.text_secondary
                    })
                    .truncate(),
            )
            .child(
                rune::row()
                    .key(format!("tab-close-{i}"))
                    .px(4.0)
                    .radius(4.0)
                    .hover_fill(theme.hover)
                    .on_press(move |s: &mut State| s.close_tab(i))
                    .child(rune::text("×").color(theme.text_secondary)),
            );
        pill = if active {
            pill.fill(theme.control_off)
        } else {
            pill.fill(theme.card).hover_fill(theme.hover)
        };
        bar = bar.child(pill);
    }

    if let Some(shell) = &s.term {
        let active = s.show_term;
        let mut pill = rune::row()
            .key("tab-shell")
            .h(26.0)
            .px(10.0)
            .radius(6.0)
            .items_center()
            .gap(6.0)
            .border(1.0, theme.card_border)
            .on_press(|s: &mut State| s.show_term = true)
            .child(
                rune::text(shell.title.clone())
                    .color(if active {
                        theme.text
                    } else {
                        theme.text_secondary
                    })
                    .truncate(),
            )
            .child(
                rune::row()
                    .key("tab-shell-close")
                    .px(4.0)
                    .radius(4.0)
                    .hover_fill(theme.hover)
                    .on_press(|s: &mut State| s.close_terminal())
                    .child(rune::text("×").color(theme.text_secondary)),
            );
        pill = if active {
            pill.fill(theme.control_off)
        } else {
            pill.fill(theme.card).hover_fill(theme.hover)
        };
        bar = bar.child(pill);
    }

    bar
}

pub(super) fn header(s: &State, theme: &tok::Theme) -> El {
    let mut row = rune::row()
        .key("header")
        .w_full()
        .items_center()
        .gap(10.0)
        .child(rune::text("sftpr").font(type_::TITLE).color(theme.text));
    if let Some(tab) = s.tab() {
        row = row
            .child(rune::text(tab.site.title().to_string()).color(theme.text_secondary))
            .child(rune::el().grow(1.0));
        if s.show_term && s.term.is_some() {
            row = row.child(button(
                "term-local",
                "Local shell",
                theme,
                |s: &mut State| s.open_local_terminal(),
            ));
        } else {
            row = row
                .child(button(
                    "view-hidden",
                    if s.show_hidden {
                        "Hidden shown"
                    } else {
                        "Hidden off"
                    },
                    theme,
                    |s: &mut State| s.toggle_hidden(),
                ))
                .child(button(
                    "view-sort",
                    &format!(
                        "Sort: {}{}",
                        s.sort.label(),
                        if s.sort_asc { " ↑" } else { " ↓" }
                    ),
                    theme,
                    |s: &mut State| s.cycle_sort(),
                ))
                .child(button("view-order", "⇅", theme, |s: &mut State| {
                    s.flip_sort()
                }))
                .child(button(
                    "view-preview",
                    if s.show_preview {
                        "Preview on"
                    } else {
                        "Preview off"
                    },
                    theme,
                    |s: &mut State| s.toggle_preview(),
                ))
                .child(button("view-compare", "Compare", theme, |s: &mut State| {
                    s.open_compare()
                }))
                .child(button(
                    "view-bookmarks",
                    "Bookmarks",
                    theme,
                    |s: &mut State| s.open_bookmarks(),
                ));
            if s.term.is_some() {
                row = row.child(button("term-show", "Show shell", theme, |s: &mut State| {
                    s.show_term = true
                }));
            }
            row = row
                .child(button("term-open", "Shell", theme, |s: &mut State| {
                    s.open_terminal()
                }))
                .child(button(
                    "term-local",
                    "Local shell",
                    theme,
                    |s: &mut State| s.open_local_terminal(),
                ));
        }
        row = row
            .child(button("open-history", "History", theme, |s: &mut State| {
                s.open_history()
            }))
            .child(button(
                "open-settings",
                "Settings",
                theme,
                |s: &mut State| s.open_settings(),
            ))
            .child(button("open-shortcuts", "?", theme, |s: &mut State| {
                s.open_shortcuts()
            }))
            .child(button(
                "disconnect",
                "Disconnect",
                theme,
                |s: &mut State| s.disconnect(),
            ));
    } else {
        row = row
            .child(rune::text("Saved sites").color(theme.text_secondary))
            .child(rune::el().grow(1.0))
            .child(button("open-history", "History", theme, |s: &mut State| {
                s.open_history()
            }))
            .child(button(
                "open-settings",
                "Settings",
                theme,
                |s: &mut State| s.open_settings(),
            ));
    }
    row.child(rune::text(&s.status).color(theme.text_secondary).truncate())
}

pub(super) fn form_field(label: &str, input: El, theme: &tok::Theme) -> El {
    rune::col()
        .w_full()
        .gap(2.0)
        .child(rune::text(label).color(theme.text_secondary))
        .child(input)
}

pub(super) fn sites_panel(s: &State, theme: &tok::Theme) -> El {
    let mut actions = rune::row()
        .key("sites-actions")
        .w_full()
        .items_center()
        .gap(8.0)
        .child(button("site-new", "New site", theme, |s: &mut State| {
            s.open_site_editor(None)
        }))
        .child(button(
            "site-import",
            "Import OpenSSH",
            theme,
            |s: &mut State| s.open_import_openssh(),
        ));
    if s.site_sel < s.sites.len() {
        let sel = s.site_sel;
        actions = actions
            .child(button(
                "site-connect",
                "Connect",
                theme,
                move |s: &mut State| s.connect(sel),
            ))
            .child(button("site-edit", "Edit", theme, move |s: &mut State| {
                s.open_site_editor(Some(sel))
            }))
            .child(button(
                "site-delete",
                "Delete",
                theme,
                move |s: &mut State| s.confirm_delete_site(sel),
            ));
    }
    let mut list = rune::col()
        .key("sites")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(2.0)
        .scroll(ScrollSpec::default());
    if s.sites.is_empty() {
        list = list.child(
            rune::text("No saved sites yet — click New site or Import OpenSSH.")
                .color(theme.text_secondary)
                .px(8.0)
                .py(6.0),
        );
    }
    for (i, site) in s.sites.iter().enumerate() {
        let selected = i == s.site_sel;
        let account = format!("{}@{}:{}", site.user, site.host, site.port);
        let mut row = rune::row()
            .key(format!("site-{i}"))
            .w_full()
            .h(30.0)
            .px(10.0)
            .radius(6.0)
            .items_center()
            .gap(12.0)
            .on_press(move |s: &mut State| s.site_sel = i)
            .on_double_press(move |s: &mut State| s.connect(i))
            .child(
                rune::text(site.title().to_string())
                    .color(theme.text)
                    .w(240.0)
                    .truncate(),
            )
            .child(rune::text(account).color(theme.text_secondary).truncate());
        row = if selected {
            row.fill(theme.control_off)
        } else {
            row.hover_fill(theme.hover)
        };
        list = list.child(row);
    }
    rune::col()
        .key("sites-panel")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(8.0)
        .child(actions)
        .child(list)
}

pub(super) fn panes(s: &State, theme: &tok::Theme) -> El {
    rune::row()
        .key("panes")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(12.0)
        .child(pane(s, theme, Side::Local))
        .child(pane(s, theme, Side::Remote))
}

fn pane(s: &State, theme: &tok::Theme, side: Side) -> El {
    let Some(tab) = s.tab() else {
        return rune::el();
    };
    let name = match side {
        Side::Local => "Local",
        Side::Remote => "Remote",
    };
    let focused = s.focus == side;
    let (entries, selected, path_edit, filter_edit) = match side {
        Side::Local => (
            &tab.local_entries,
            tab.local_sel,
            &tab.local_path_input,
            &tab.local_filter,
        ),
        Side::Remote => (
            &tab.remote_entries,
            tab.remote_sel,
            &tab.remote_path_input,
            &tab.remote_filter,
        ),
    };
    let marked = match side {
        Side::Local => &tab.local_marked,
        Side::Remote => &tab.remote_marked,
    };
    let visible = tab.visible_indices(side);
    let filter_active = !filter_edit.text.trim().is_empty();
    let mut filter_row = rune::row()
        .key(format!("{name}-filter-row"))
        .w_full()
        .items_center()
        .gap(6.0)
        .child(
            text_input(filter_edit, type_::BODY)
                .key(format!("{name}-filter"))
                .label(format!("{name} filter"))
                .placeholder("Filter files…", theme.text_secondary)
                .single_line()
                .grow(1.0)
                .h(24.0)
                .on_edit(move |s: &mut State| {
                    let tab = s.tab_mut().expect("pane requires tab");
                    match side {
                        Side::Local => &mut tab.local_filter,
                        Side::Remote => &mut tab.remote_filter,
                    }
                }),
        );
    if filter_active {
        filter_row = filter_row
            .child(
                rune::text(format!("{}/{}", visible.len(), entries.len()))
                    .color(theme.text_secondary),
            )
            .child(button(
                format!("{name}-filter-clear"),
                "×",
                theme,
                move |s: &mut State| s.clear_filter(side),
            ));
    }
    let mut head = rune::col()
        .key(format!("{name}-head"))
        .w_full()
        .gap(6.0)
        .child(
            rune::row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(
                    rune::text(if focused {
                        format!("{name} •")
                    } else {
                        name.into()
                    })
                    .font(type_::TITLE)
                    .color(if focused {
                        theme.text
                    } else {
                        theme.text_secondary
                    }),
                )
                .child(
                    text_input(path_edit, type_::BODY)
                        .key(format!("{name}-path"))
                        .label(format!("{name} path"))
                        .placeholder("Path", theme.text_secondary)
                        .single_line()
                        .grow(1.0)
                        .h(24.0)
                        .on_edit(move |s: &mut State| {
                            let tab = s.tab_mut().expect("pane requires tab");
                            match side {
                                Side::Local => &mut tab.local_path_input,
                                Side::Remote => &mut tab.remote_path_input,
                            }
                        })
                        .on_submit(move |s: &mut State, _tx: &mut Tx| s.submit_path(side)),
                )
                .child(
                    rune::text(if marked.is_empty() {
                        String::new()
                    } else {
                        format!("{} marked", marked.len())
                    })
                    .color(theme.text_secondary),
                ),
        )
        .child(filter_row);
    let send = match side {
        Side::Local => ("Upload ›", "send"),
        Side::Remote => ("‹ Download", "send"),
    };
    let mut buttons = rune::row()
        .key(format!("{name}-actions"))
        .w_full()
        .gap(6.0)
        .child(button(
            format!("{name}-up"),
            "Up",
            theme,
            move |s: &mut State| s.up(side),
        ))
        .child(button(
            format!("{name}-refresh"),
            "Refresh",
            theme,
            move |s: &mut State| match side {
                Side::Local => s.refresh_local(),
                Side::Remote => s.reload_remote(),
            },
        ))
        .child(button(
            format!("{name}-{}", send.1),
            send.0,
            theme,
            move |s: &mut State| match side {
                Side::Local => s.upload(),
                Side::Remote => s.download(),
            },
        ))
        .child(button(
            format!("{name}-new"),
            "New folder",
            theme,
            move |s: &mut State| s.prompt_new_folder(side),
        ))
        .child(button(
            format!("{name}-rename"),
            "Rename",
            theme,
            move |s: &mut State| s.prompt_rename(side),
        ))
        .child(button(
            format!("{name}-edit"),
            "Edit",
            theme,
            move |s: &mut State| s.open_editor(side),
        ))
        .child(button(
            format!("{name}-delete"),
            "Delete",
            theme,
            move |s: &mut State| s.confirm_delete(side),
        ));
    buttons = buttons.child(rune::el().grow(1.0));
    head = head.child(buttons);

    let mut list = rune::col()
        .key(format!("{name}-list"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(1.0)
        .scroll(ScrollSpec::default());
    if visible.is_empty() {
        list = list.child(
            rune::text(if filter_active {
                "(no matches)"
            } else {
                "(empty)"
            })
            .color(theme.text_secondary)
            .px(8.0)
            .py(6.0),
        );
    }
    for i in visible {
        let entry = &entries[i];
        list = list.child(file_row(
            format!("{name}-row-{i}"),
            entry,
            selected == Some(i),
            marked.contains(&entry.name),
            theme,
            move |s: &mut State, tx: &mut Tx| s.row_press(side, i, tx.mods()),
            move |s: &mut State| s.open(side, i),
        ));
    }
    rune::col()
        .key(format!("{name}-pane"))
        .w_frac(0.5)
        .h_full()
        .min_h(0.0)
        .gap(6.0)
        .child(head)
        .child(list)
}

fn file_row(
    key: String,
    entry: &Entry,
    selected: bool,
    marked: bool,
    theme: &tok::Theme,
    press: impl Fn(&mut State, &mut Tx) + 'static,
    open: impl Fn(&mut State) + 'static,
) -> El {
    let label = if entry.is_dir {
        format!("{}/", entry.name)
    } else {
        entry.name.clone()
    };
    let foreground = if entry.is_dir {
        theme.text
    } else {
        theme.text_secondary
    };
    let mut row = rune::row()
        .key(key)
        .w_full()
        .h(24.0)
        .px(8.0)
        .radius(5.0)
        .items_center()
        .gap(10.0)
        .on_press_tx(press)
        .on_double_press(open)
        .child(
            rune::text(if marked { "✓" } else { "" })
                .w(12.0)
                .color(theme.text),
        )
        .child(rune::text(label).color(foreground).grow(1.0).truncate())
        .child(
            rune::text(if entry.is_dir {
                String::new()
            } else {
                size_label(entry.size)
            })
            .w(68.0)
            .color(theme.text_secondary),
        )
        .child(
            rune::text(modified_label(entry.modified))
                .w(112.0)
                .color(theme.text_secondary),
        );
    row = if selected {
        row.fill(theme.control_off)
    } else if marked {
        row.fill(theme.control_track)
    } else {
        row.hover_fill(theme.hover)
    };
    row
}

pub(super) fn footer(s: &State, theme: &tok::Theme) -> El {
    let discovering = s.discovering_transfers();
    if s.queue.is_empty() && s.pending.is_empty() && !discovering {
        return rune::col().key("footer").w_full();
    }
    let active = s
        .queue
        .iter()
        .filter(|t| t.status == Status::Active)
        .count();
    let queued = s
        .queue
        .iter()
        .filter(|t| t.status == Status::Queued)
        .count();
    let waiting = s.pending.len();
    let discovery = if discovering {
        " · Finding files…"
    } else {
        ""
    };
    let mut col = rune::col().key("footer").w_full().gap(4.0).child(
        rune::row()
            .key("queue-head")
            .w_full()
            .items_center()
            .gap(10.0)
            .child(
                rune::text(format!(
                    "Transfers · {active} active, {queued} queued, {waiting} waiting for a site{discovery}"
                ))
                .color(theme.text_secondary),
            )
            .child(rune::el().grow(1.0))
            .child(button(
                "queue-pause",
                if s.paused { "Resume" } else { "Pause" },
                theme,
                |s: &mut State| s.toggle_pause(),
            ))
            .child(button(
                "queue-cancel-all",
                "Cancel all",
                theme,
                |s: &mut State| s.cancel_all(),
            ))
            .child(button(
                "queue-clear",
                "Clear finished",
                theme,
                |s: &mut State| s.clear_finished(),
            )),
    );
    // Rows an earlier run saved are shown before their site connects.
    for (index, row) in s.pending.iter().enumerate().take(3) {
        let name = if row.direction == "upload" {
            remote::base_name(&row.local_path)
        } else {
            remote::base_name(&row.remote_path)
        };
        col = col.child(
            rune::row()
                .key(format!("pending-{index}"))
                .w_full()
                .items_center()
                .gap(10.0)
                .child(
                    rune::text(name)
                        .color(theme.text_secondary)
                        .grow(1.0)
                        .truncate(),
                )
                .child(
                    rune::text(format!("waiting for {}", row.site_name))
                        .color(theme.text_secondary),
                )
                .child(button(
                    format!("pending-remove-{index}"),
                    "Remove",
                    theme,
                    move |s: &mut State| s.forget_pending(index),
                )),
        );
    }
    // The last few files are the ones being worked on; older rows stay in the list.
    for transfer in s
        .queue
        .iter()
        .rev()
        .take(5)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let id = transfer.id;
        let size = transfer.job.size;
        let fraction = if size == 0 {
            0.0
        } else {
            (transfer.done as f32 / size as f32).clamp(0.0, 1.0)
        };
        let state = match (&transfer.error, transfer.status) {
            (Some(err), _) => format!("failed: {err}"),
            (None, Status::Active) => format!(
                "{:.0}% · {}/s",
                fraction * 100.0,
                size_label(transfer.speed.max(0.0) as u64)
            ),
            (None, Status::Done) => "done".to_string(),
            (None, status) => status.label().to_string(),
        };
        let bar = rune::row()
            .key(format!("xfer-track-{id}"))
            .w(200.0)
            .h(4.0)
            .radius(2.0)
            .fill(theme.control_track)
            .child(
                rune::row()
                    .h(4.0)
                    .radius(2.0)
                    .w_frac(fraction.max(0.001))
                    .fill(if transfer.error.is_some() {
                        theme.text_secondary
                    } else {
                        theme.indicator
                    }),
            );
        let mut row = rune::row()
            .key(format!("xfer-{id}"))
            .w_full()
            .items_center()
            .gap(10.0)
            .child(
                rune::text(transfer.job.display_name())
                    .color(theme.text)
                    .grow(1.0)
                    .truncate(),
            )
            .child(bar)
            .child(rune::text(state).color(theme.text_secondary));
        row = match transfer.status {
            Status::Conflict => row.child(button(
                format!("xfer-resolve-{id}"),
                "Resolve",
                theme,
                move |s: &mut State| s.sheet = Some(Sheet::Conflict { id }),
            )),
            Status::Queued | Status::Active => row.child(button(
                format!("xfer-cancel-{id}"),
                "Cancel",
                theme,
                move |s: &mut State| s.cancel(id),
            )),
            Status::Failed => row.child(button(
                format!("xfer-retry-{id}"),
                "Retry",
                theme,
                move |s: &mut State| s.retry(id),
            )),
            _ => row,
        };
        col = col.child(row);
    }
    col
}

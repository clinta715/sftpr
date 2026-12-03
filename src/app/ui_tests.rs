use super::*;
use accesskit::Role;
use egui_kittest::kittest::{Key, Queryable};
use egui_kittest::Harness;

fn start(app: App) -> Harness<'static, App> {
    let mut harness = Harness::builder()
        .with_size([1280.0, 800.0])
        .with_max_steps(8)
        .build_state(|ctx, app| app.ui(ctx), app);
    harness.run();
    harness
}

fn center(node: &egui_kittest::kittest::Node) -> egui::Pos2 {
    let rect = node.raw_bounds().expect("node has bounds");
    egui::Pos2::new(
        ((rect.x0 + rect.x1) / 2.0) as f32,
        ((rect.y0 + rect.y1) / 2.0) as f32,
    )
}

fn click_at(harness: &mut Harness<App>, pos: egui::Pos2, button: egui::PointerButton) {
    let modifiers = egui::Modifiers::default();
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(pos));
    harness.step();
    harness.input_mut().events.push(egui::Event::PointerButton {
        pos,
        button,
        pressed: true,
        modifiers,
    });
    harness.step();
    harness.input_mut().events.push(egui::Event::PointerButton {
        pos,
        button,
        pressed: false,
        modifiers,
    });
    harness.step();
    harness.run();
}

fn test_tab_named(app: &mut App, id: u64, title: &str) -> usize {
    let site = Site {
        name: title.into(),
        host: "example.org".into(),
        ..Default::default()
    };
    let local = config::home_dir();
    std::fs::create_dir_all(&local).unwrap();
    let mut tab = ConnTab::new(id, None, &site, local.to_string_lossy().into_owned());
    tab.connecting = false;
    tab.status = "Connected".into();
    tab.title = title.into();
    app.conns.push(tab);
    app.view = View::Conn(app.conns.len() - 1);
    app.conns.len() - 1
}

fn test_tab(app: &mut App) -> usize {
    test_tab_named(app, 1, "Test")
}

#[test]
fn imports_only_selected_new_openssh_aliases() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let ssh = config::home_dir().join(".ssh");
    std::fs::create_dir_all(&ssh).unwrap();
    std::fs::write(
        ssh.join("config"),
        "Host existing other bastion\n User ops\n HostName %h.example.test\n Host other\n ProxyJump bastion\n",
    ).unwrap();
    let mut app = App::test_instance();
    app.sites.push(Site {
        name: "Existing".into(),
        ..Site::default()
    });
    let mut harness = start(app);
    harness.get_by_label("Import OpenSSH").click();
    harness.run();
    assert!(harness
        .query_by_role_and_label(Role::CheckBox, "existing")
        .is_none());
    assert!(harness.get_by_label("Import selected").is_disabled());
    harness
        .get_by_role_and_label(Role::CheckBox, "other")
        .click();
    harness.run();
    harness.get_by_label("Import selected").click();
    harness.run();

    assert_eq!(harness.state().sites.len(), 2);
    let (sites, _, warnings) = config::load();
    assert!(warnings.is_empty());
    assert_eq!(sites[1].host, "other.example.test");
    assert!(sites[1].use_agent);
    assert_eq!(sites[1].jump.as_ref().unwrap().host, "bastion.example.test");
}

#[test]
fn create_site_from_dialog() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut harness = start(App::test_instance());

    harness.get_by_label("New site").click();
    harness.run();

    let inputs: Vec<_> = harness.get_all_by_role(Role::TextInput).collect();
    inputs[0].type_text("My Site");
    inputs[1].type_text("example.org");
    inputs[2].type_text("alice");
    harness.run();
    harness.get_by_label("Save").click();
    harness.run();

    let app = harness.state();
    assert_eq!(app.sites.len(), 1);
    assert_eq!(app.sites[0].name, "My Site");
    assert_eq!(app.sites[0].host, "example.org");
    assert_eq!(app.sites[0].user, "alice");
    assert!(app.editor.is_none());
    assert!(harness.query_by_label("example.org").is_some());
    assert!(config::config_dir().join("config.json").exists());
}

#[test]
fn settings_toggle_via_menu() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut harness = start(App::test_instance());

    harness.get_by_label("View").click();
    harness.run();
    harness.get_by_label("Settings...").click();
    harness.run();
    assert!(harness.query_by_label("Settings").is_some());

    let confirm = harness.get_by_label("Confirm exit with open tabs/transfers");
    confirm.click();
    harness.run();
    assert!(!harness.state().prefs.confirm_exit);

    let overwrite = harness.get_by_label("Overwrite existing files");
    overwrite.click();
    harness.run();
    assert!(harness.state().prefs.overwrite);
}

#[test]
fn f1_opens_shortcut_help() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut harness = start(App::test_instance());

    harness.press_key(egui::Key::F1);
    harness.run();
    assert!(matches!(harness.state().dialog, Some(Dialog::Shortcuts)));
    assert!(harness.query_by_label("Keyboard shortcuts").is_some());
    assert!(harness.query_by_label("Ctrl+P").is_some());
}

#[test]
fn local_pane_renders_and_sorts() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab(&mut app);
    app.conns[0].local_entries = vec![
        Entry {
            name: "b.txt".into(),
            is_dir: false,
            is_file: true,
            size: 2,
            modified: None,
        },
        Entry {
            name: "a.txt".into(),
            is_dir: false,
            is_file: true,
            size: 1,
            modified: None,
        },
        Entry {
            name: "dir".into(),
            is_dir: true,
            is_file: false,
            size: 0,
            modified: None,
        },
    ];
    sort_entries(&mut app.conns[0].local_entries, 0, true);

    let mut harness = start(app);
    assert!(harness.query_by_label("[dir]").is_some());
    assert!(harness.query_by_label("a.txt").is_some());
    assert!(harness.query_by_label("Not connected.").is_some());

    let headers: Vec<_> = harness.get_all_by_label("Name ^").collect();
    assert_eq!(headers.len(), 1);
    headers[0].click();
    harness.run();
    let app = harness.state();
    assert!(!app.conns[0].sort_asc);
    assert_eq!(app.conns[0].local_entries[0].name, "dir");
    assert_eq!(app.conns[0].local_entries[2].name, "a.txt");
}

#[test]
fn filters_each_pane_and_excludes_hidden_names_from_selection() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab(&mut app);
    let tab = &mut app.conns[0];
    let entry = |name: &str| Entry {
        name: name.into(),
        is_dir: false,
        is_file: true,
        size: 1,
        modified: None,
    };
    tab.local_entries = ["a.txt", "b.bin", "c.txt"].map(entry).to_vec();
    tab.remote_entries = ["report.csv", "notes.md"].map(entry).to_vec();
    tab.local_sel = ["a.txt".to_string(), "b.bin".to_string()].into();
    tab.local_anchor = Some("a.txt".into());
    tab.focus = Side::Local;
    let mut harness = start(app);
    harness.press_key_modifiers(egui::Modifiers::CTRL, egui::Key::F);
    harness.run();
    harness
        .input_mut()
        .events
        .push(egui::Event::Text("TXT".into()));
    harness.run();
    assert!(harness.query_by_label("a.txt").is_some());
    assert!(harness.query_by_label("b.bin").is_none());
    assert!(harness.query_by_label("notes.md").is_some());

    let app = harness.state_mut();
    app.apply_table_out(
        0,
        Side::Local,
        TableOut {
            clicked: Some(("c.txt".into(), 2)),
            double: None,
            dragged: None,
            sorted: None,
            menu: None,
        },
    );
    assert_eq!(
        app.conns[0].local_sel,
        ["a.txt".into(), "c.txt".into()].into()
    );
    assert_eq!(
        app.transfer_names(0, Side::Local, "a.txt"),
        ["a.txt", "c.txt"]
    );
    harness.press_key(egui::Key::Escape);
    harness.run();
    assert!(harness.query_by_label("b.bin").is_some());
    assert!(!harness.state().conns[0].local_sel.contains("b.bin"));

    let report = center(&harness.get_by_label("report.csv"));
    click_at(&mut harness, report, egui::PointerButton::Primary);
    assert!(harness.state().conns[0].focus == Side::Remote);
    harness.press_key_modifiers(egui::Modifiers::CTRL, egui::Key::F);
    harness.run();
    harness
        .input_mut()
        .events
        .push(egui::Event::Text("csv".into()));
    harness.run();
    assert!(harness.query_by_label("report.csv").is_some());
    assert!(harness.query_by_label("notes.md").is_none());
    assert!(harness.query_by_label("b.bin").is_some());
    harness.state_mut().navigate_remote(0, "/different".into());
    assert!(harness.state().conns[0].remote_filter.is_none());
}

#[test]
fn preview_panel_renders_text() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab(&mut app);
    app.prefs.preview_visible = true;
    app.conns[0].preview = PreviewState {
        path: "notes.txt".into(),
        name: "notes.txt".into(),
        text: "hello preview".into(),
        ..Default::default()
    };

    let harness = start(app);
    assert!(harness.query_by_label("Preview").is_some());
    assert!(harness.query_all_by_value("hello preview").next().is_some());
}

#[test]
fn history_dialog_shows_entry() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    history::clear();
    history::log(HistoryEntry {
        timestamp: "2026-01-01T00:00:00+00:00".into(),
        epoch: 0.0,
        source_path: "/src".into(),
        destination_path: "/dst".into(),
        direction: "upload".into(),
        hostname: "h".into(),
        username: "u".into(),
        file_size: 4,
        status: "success".into(),
        error_message: None,
        duration: Some(0.1),
    });
    let mut harness = start(App::test_instance());
    harness.get_by_label("History").click();
    harness.run();
    assert!(harness.query_by_label("Transfer history").is_some());
    assert!(harness.query_all_by_value("upload").next().is_some());
    assert!(harness.query_all_by_value("/src -> /dst").next().is_some());
}

#[test]
fn pause_button_toggles_queue() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut harness = start(App::test_instance());
    harness.get_by_label("Pause").simulate_click();
    harness.run();
    assert!(harness.state().queue.paused);
    harness.get_by_label("Resume").click();
    harness.run();
    assert!(!harness.state().queue.paused);
}

#[test]
fn rename_tab_dialog() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    let tab = test_tab(&mut app);
    app.view = View::Sites;
    app.dialog = Some(Dialog::RenameTab(View::Conn(tab), String::new()));

    let mut harness = start(app);
    assert!(harness.query_by_label("Rename tab").is_some());
    let input = harness.get_by_role(Role::TextInput);
    input.type_text("Renamed");
    harness.run();
    harness.get_by_label("OK").click();
    harness.run();
    assert_eq!(harness.state().conns[0].title, "Renamed");
}

#[test]
fn delete_site_requires_confirmation() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    app.sites.push(Site {
        name: "Doomed".into(),
        host: "example.org".into(),
        ..Default::default()
    });
    app.sites_sel = Some(0);
    let mut harness = start(app);

    harness.get_by_label("Delete").click();
    harness.run();
    assert!(harness.query_by_label("Delete site").is_some());
    assert_eq!(harness.state().sites.len(), 1);

    let deletes: Vec<_> = harness.get_all_by_label("Delete").collect();
    deletes.last().unwrap().click();
    harness.run();
    assert!(harness.state().sites.is_empty());
}

#[test]
fn new_folder_button_creates_local_directory() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab(&mut app);
    app.conns[0].focus = Side::Local;
    let local = PathBuf::from(&app.conns[0].local_path);
    let mut harness = start(app);

    harness.get_by_label("New folder").click();
    harness.run();
    let inputs: Vec<_> = harness.get_all_by_role(Role::TextInput).collect();
    let input = inputs.last().expect("dialog input");
    input.press_keys(&[Key::Backspace; 14]);
    harness.run();
    let inputs: Vec<_> = harness.get_all_by_role(Role::TextInput).collect();
    inputs.last().unwrap().type_text("newdir");
    harness.run();
    harness.get_by_label("OK").click();
    harness.run();
    assert!(local.join("newdir").is_dir());
}

#[test]
fn context_menu_deletes_local_file() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab(&mut app);
    app.conns[0].focus = Side::Local;
    let local = PathBuf::from(&app.conns[0].local_path);
    std::fs::write(local.join("victim.txt"), b"x").unwrap();
    app.refresh_local(0);

    let mut harness = start(app);
    let node = harness.get_by_label("victim.txt");
    let rect = node.raw_bounds().expect("bounds");
    let pos = egui::Pos2::new(200.0, ((rect.y0 + rect.y1) / 2.0) as f32);
    click_at(&mut harness, pos, egui::PointerButton::Secondary);
    assert!(harness.query_by_label("Copy Path").is_some());
    let deletes: Vec<_> = harness.get_all_by_label("Delete").collect();
    assert!(deletes.len() >= 2, "toolbar + context menu Delete");
    deletes.last().unwrap().click();
    harness.run();
    assert!(harness.query_by_label("Confirm delete").is_some());
    let deletes: Vec<_> = harness.get_all_by_label("Delete").collect();
    deletes.last().unwrap().click();
    harness.run();
    assert!(!local.join("victim.txt").exists());
}

#[test]
fn context_menu_copies_path() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab(&mut app);
    let local = PathBuf::from(&app.conns[0].local_path);
    std::fs::write(local.join("copy-me.txt"), b"x").unwrap();
    app.refresh_local(0);

    let mut harness = start(app);
    let node = harness.get_by_label("copy-me.txt");
    let rect = node.raw_bounds().expect("bounds");
    let pos = egui::Pos2::new(200.0, ((rect.y0 + rect.y1) / 2.0) as f32);
    click_at(&mut harness, pos, egui::PointerButton::Secondary);
    harness.get_by_label("Copy Path").click();
    let expected = local.join("copy-me.txt").to_string_lossy().into_owned();
    let mut copied = None;
    for _ in 0..6 {
        harness.step();
        if let Some(text) = harness
            .output()
            .platform_output
            .commands
            .iter()
            .find_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            })
        {
            copied = Some(text);
            break;
        }
    }
    assert_eq!(copied.as_deref(), Some(expected.as_str()));
}

fn transfer_menu_app() -> App {
    let mut app = App::test_instance();
    test_tab(&mut app);
    let local = PathBuf::from(&app.conns[0].local_path);
    std::fs::write(local.join("up.txt"), b"x").unwrap();
    std::fs::create_dir_all(local.join("updir")).unwrap();
    app.refresh_local(0);
    app.conns[0].remote_entries = vec![
        Entry {
            name: "down.txt".into(),
            is_dir: false,
            is_file: true,
            size: 1,
            modified: None,
        },
        Entry {
            name: "downdir".into(),
            is_dir: true,
            is_file: false,
            size: 0,
            modified: None,
        },
    ];
    app.conns[0].remote_loading = false;
    app
}

/// Toolbar Upload/Download labels plus whatever the row menu adds.
fn menu_transfer_counts(app: App, label: &str) -> (usize, usize) {
    let mut harness = start(app);
    let pos = center(&harness.get_by_label(label));
    click_at(&mut harness, pos, egui::PointerButton::Secondary);
    (
        harness.get_all_by_label("Upload").count(),
        harness.get_all_by_label("Download").count(),
    )
}

#[test]
fn context_menu_transfer_matches_pane() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    // Local pane: Upload (toolbar + menu), no Download menu item.
    assert_eq!(menu_transfer_counts(transfer_menu_app(), "up.txt"), (2, 1));
    assert_eq!(menu_transfer_counts(transfer_menu_app(), "[updir]"), (2, 1));
    // Remote pane: Download (toolbar + menu), no Upload menu item.
    assert_eq!(
        menu_transfer_counts(transfer_menu_app(), "down.txt"),
        (1, 2)
    );
    assert_eq!(
        menu_transfer_counts(transfer_menu_app(), "[downdir]"),
        (1, 2)
    );
}

#[test]
fn context_menu_uploads_whole_selection() {
    let _guard = crate::test_support::lock();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(crate::test_support::start());
    let local_dir = server.root.join("local");
    std::fs::create_dir_all(&local_dir).unwrap();
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(local_dir.join(name), name.as_bytes()).unwrap();
    }

    let mut site = server.site.clone();
    site.local_dir = local_dir.to_string_lossy().into_owned();
    let mut app = App::test_instance();
    app.sites.push(site);
    app.sites_sel = Some(0);
    let mut harness = start(app);
    harness.get_by_label("Connect").click();
    for _ in 0..100 {
        harness.step();
        std::thread::sleep(std::time::Duration::from_millis(20));
        if harness
            .state()
            .conns
            .first()
            .map(|c| c.remote.is_some() && !c.remote_loading)
            .unwrap_or(false)
        {
            break;
        }
    }
    assert!(harness.state().conns[0].remote.is_some());

    harness.state_mut().conns[0]
        .local_sel
        .extend(["a.txt".to_string(), "b.txt".to_string()]);
    harness.run();

    // Right-click one selected row; Upload must take the whole selection.
    let pos = center(&harness.get_by_label("b.txt"));
    click_at(&mut harness, pos, egui::PointerButton::Secondary);
    harness.get_all_by_label("Upload").last().unwrap().click();
    harness.step();

    for _ in 0..100 {
        harness.step();
        std::thread::sleep(std::time::Duration::from_millis(20));
        if server.root.join("a.txt").exists() && server.root.join("b.txt").exists() {
            break;
        }
    }
    assert!(server.root.join("a.txt").exists(), "a.txt not uploaded");
    assert!(server.root.join("b.txt").exists(), "b.txt not uploaded");
    assert!(
        !server.root.join("c.txt").exists(),
        "unselected file uploaded"
    );
}

#[test]
fn transfer_names_follow_selection() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = transfer_menu_app();
    let tab = &mut app.conns[0];
    tab.local_sel
        .extend(["up.txt".to_string(), "updir".to_string()]);
    tab.remote_sel.insert("down.txt".to_string());

    assert_eq!(
        app.transfer_names(0, Side::Local, "up.txt"),
        ["updir", "up.txt"]
    );
    assert_eq!(
        app.transfer_names(0, Side::Remote, "down.txt"),
        ["down.txt"]
    );
    // Clicked row outside the selection: only that row transfers.
    assert_eq!(app.transfer_names(0, Side::Remote, "downdir"), ["downdir"]);
}

#[cfg(unix)]
#[test]
fn refresh_keeps_only_existing_selection() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab(&mut app);
    let local = PathBuf::from(&app.conns[0].local_path);
    std::fs::write(local.join("a.txt"), b"a").unwrap();
    std::fs::write(local.join("b.txt"), b"b").unwrap();

    app.conns[0]
        .local_sel
        .extend(["a.txt".to_string(), "gone.txt".to_string()]);
    app.conns[0].local_anchor = Some("gone.txt".into());
    app.refresh_local(0);
    assert_eq!(app.conns[0].local_sel, HashSet::from(["a.txt".to_string()]));
    assert_eq!(app.conns[0].local_anchor, None);

    let id = app.conns[0].id;
    let path = app.conns[0].remote_path.clone();
    app.conns[0]
        .remote_sel
        .extend(["b.txt".to_string(), "gone.txt".to_string()]);
    app.conns[0].remote_anchor = Some("gone.txt".into());
    app.tx
        .send(Event::Listed {
            conn: id,
            path,
            result: Ok(vec![
                Entry {
                    name: "b.txt".into(),
                    is_dir: false,
                    is_file: true,
                    size: 1,
                    modified: None,
                },
                Entry {
                    name: "a.txt".into(),
                    is_dir: false,
                    is_file: true,
                    size: 1,
                    modified: None,
                },
            ]),
        })
        .unwrap();
    app.drain_events();
    assert_eq!(
        app.conns[0].remote_sel,
        HashSet::from(["b.txt".to_string()])
    );
    assert_eq!(app.conns[0].remote_anchor, None);

    // Navigation still starts with a clean selection.
    app.conns[0].local_sel.insert("a.txt".into());
    app.conns[0].local_anchor = Some("a.txt".into());
    app.navigate_local(0, local);
    assert!(app.conns[0].local_sel.is_empty());
    assert_eq!(app.conns[0].local_anchor, None);
}

#[test]
fn local_listing_respects_follow_symlinks() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let dir = std::env::temp_dir().join(format!("sftpr-symlink-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("real")).unwrap();
    std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();

    let no_follow = list_local(&dir, false, false, false).unwrap();
    let link = no_follow.iter().find(|e| e.name == "link").unwrap();
    assert!(!link.is_dir, "symlink must stay a plain entry");

    let follow = list_local(&dir, false, true, false).unwrap();
    assert!(follow.iter().find(|e| e.name == "link").unwrap().is_dir);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn event_drain_is_bounded_per_frame() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    for i in 0..MAX_EVENTS_PER_FRAME + 5 {
        app.tx.send(Event::Toast(format!("m{i}"))).unwrap();
    }
    assert!(!app.drain_events(), "burst must spill to the next frame");
    assert!(app.drain_events(), "remaining events drain next");
}

#[test]
fn connect_failure_clears_stale_hostkey_prompt() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab(&mut app);
    let (reply, _rx) = oneshot::channel();
    app.hostkey = Some(HostKeyUi {
        conn: 1,
        host: "example.org".into(),
        port: 22,
        fingerprint: "fp".into(),
        changed: false,
        reply: Some(reply),
    });
    app.tx
        .send(Event::ConnectFailed {
            conn: 1,
            err: "Connection timed out after 45 seconds".into(),
        })
        .unwrap();
    app.drain_events();
    assert!(app.hostkey.is_none());
}

#[test]
fn hidden_context_menu_item_is_not_rendered() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab(&mut app);
    app.prefs.hidden_menu.push("delete".into());
    let local = PathBuf::from(&app.conns[0].local_path);
    std::fs::write(local.join("keep.txt"), b"x").unwrap();
    app.refresh_local(0);

    let mut harness = start(app);
    let node = harness.get_by_label("keep.txt");
    let rect = node.raw_bounds().expect("bounds");
    let pos = egui::Pos2::new(200.0, ((rect.y0 + rect.y1) / 2.0) as f32);
    click_at(&mut harness, pos, egui::PointerButton::Secondary);
    assert_eq!(harness.get_all_by_label("Delete").count(), 1);
    assert_eq!(harness.get_all_by_label("Rename").count(), 2);
}

#[test]
fn tab_context_menu_closes_others() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab_named(&mut app, 1, "First");
    test_tab_named(&mut app, 2, "Second");
    app.view = View::Conn(0);

    let mut harness = start(app);
    let pos = center(&harness.get_by_label("First"));
    click_at(&mut harness, pos, egui::PointerButton::Secondary);
    harness.get_by_label("Close other tabs").click();
    harness.run();
    assert_eq!(harness.state().conns.len(), 1);
    assert_eq!(harness.state().conns[0].title, "First");
    assert_eq!(harness.state().view, View::Conn(0));
}

#[test]
fn terminal_key_routing() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    let site = Site {
        name: "term".into(),
        host: "example.org".into(),
        connection_type: "SSH Terminal".into(),
        ..Default::default()
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tab = TermTab::new(1, site);
    tab.output = "ready".into();
    tab.status = "Closed".into();
    tab.input = Some(TermInput::Ssh(tx));
    app.terms.push(tab);
    app.view = View::Term(0);

    let mut harness = start(app);
    click_at(
        &mut harness,
        egui::Pos2::new(400.0, 300.0),
        egui::PointerButton::Primary,
    );

    harness
        .input_mut()
        .events
        .push(egui::Event::Text("ls".into()));
    harness.press_key(egui::Key::Enter);
    harness.run();
    let mut sent = Vec::new();
    while let Ok(cmd) = rx.try_recv() {
        if let crate::terminal::TermCmd::Data(data) = cmd {
            sent.extend(data);
        }
    }
    assert_eq!(String::from_utf8_lossy(&sent), "ls\r");

    harness.press_key_modifiers(egui::Modifiers::CTRL, egui::Key::C);
    harness.run();
    let mut sent = Vec::new();
    while let Ok(cmd) = rx.try_recv() {
        if let crate::terminal::TermCmd::Data(data) = cmd {
            sent.extend(data);
        }
    }
    assert_eq!(sent, vec![0x03]);

    // Ctrl+W belongs to the shell, not the tab bar.
    harness.press_key_modifiers(egui::Modifiers::CTRL, egui::Key::W);
    harness.run();
    let mut sent = Vec::new();
    while let Ok(cmd) = rx.try_recv() {
        if let crate::terminal::TermCmd::Data(data) = cmd {
            sent.extend(data);
        }
    }
    assert_eq!(sent, vec![0x17]);
    assert_eq!(harness.state().terms.len(), 1);
}

#[test]
fn connect_through_ui_lists_remote_directory() {
    let _guard = crate::test_support::lock();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(crate::test_support::start());
    std::fs::write(server.root.join("hello.txt"), b"hi").unwrap();

    let mut app = App::test_instance();
    app.sites.push(server.site.clone());
    app.sites_sel = Some(0);
    let mut harness = start(app);
    assert!(!harness.get_by_label("Connect").is_disabled());
    harness.get_by_label("Connect").click();

    let mut connected = false;
    for _ in 0..100 {
        harness.step();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let state = harness.state();
        if let Some(tab) = state.conns.first() {
            connected = tab.remote.is_some() && !tab.remote_loading;
            if connected {
                break;
            }
        }
    }
    assert!(connected, "UI connection did not complete");
    harness.run();
    let state = harness.state();
    assert_eq!(state.conns[0].status, "Connected");
    assert_eq!(state.conns[0].remote_path, "/");
    assert!(harness.query_by_label("hello.txt").is_some());
}

#[test]
fn stop_all_rejects_late_batches_and_accepts_new_tree_uploads() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(crate::test_support::start());
    let mut app = App::test_instance();
    app.sites.push(server.site.clone());
    app.sites_sel = Some(0);
    let mut harness = start(app);
    harness.get_by_label("Connect").click();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !harness
        .state()
        .conns
        .first()
        .is_some_and(|tab| tab.remote.is_some())
        && Instant::now() < deadline
    {
        harness.step();
        std::thread::sleep(Duration::from_millis(10));
    }

    let directory = config::home_dir().join("upload-tree");
    std::fs::create_dir(&directory).unwrap();
    std::fs::write(directory.join("new.txt"), b"new transfer").unwrap();
    let old_preparation = harness.state().queue.preparing.clone();
    harness.get_by_label("Stop all").click();
    harness.step();
    assert!(old_preparation.load(Ordering::Relaxed));

    let app = harness.state_mut();
    // Keep the accepted job queued so the stale event can arrive alongside it.
    app.queue.paused = true;
    let remote = app.conns[0].remote.clone().unwrap();
    app.upload_paths(0, remote, vec![directory]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while harness.state().queue.transfers.is_empty() && Instant::now() < deadline {
        harness.step();
        std::thread::sleep(Duration::from_millis(10));
    }
    let app = harness.state_mut();
    let mut old = app.queue.transfers[0].job.clone();
    old.remote_path = "/stopped.txt".into();
    app.tx
        .send(Event::Enqueue {
            jobs: vec![old],
            cancelled: old_preparation,
        })
        .unwrap();
    assert!(app.drain_events());
    assert_eq!(app.queue.transfers.len(), 1);
    assert_eq!(
        app.queue.transfers[0].job.remote_path,
        "/upload-tree/new.txt"
    );
}

#[test]
fn compares_open_folders_and_queues_selected_files() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(crate::test_support::start());
    let local = server.root.join("local");
    std::fs::create_dir(&local).unwrap();
    std::fs::write(local.join("upload.txt"), b"upload").unwrap();
    std::fs::write(server.root.join("download.txt"), b"download").unwrap();
    std::fs::write(local.join("report.txt"), b"updated report").unwrap();
    std::fs::write(server.root.join("report.txt"), b"old").unwrap();
    std::fs::create_dir(server.root.join("folder-only")).unwrap();
    let set_time = |path: &Path, elapsed| {
        std::fs::write(path, b"same size").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + elapsed)
            .unwrap();
    };
    set_time(&local.join("same.txt"), Duration::from_millis(42_500));
    set_time(&server.root.join("same.txt"), Duration::from_secs(42));
    set_time(&local.join("newer.txt"), Duration::from_secs(43));
    set_time(&server.root.join("newer.txt"), Duration::from_secs(42));

    let mut app = App::test_instance();
    let mut site = server.site.clone();
    site.local_dir = local.to_string_lossy().into_owned();
    app.sites.push(site);
    app.sites_sel = Some(0);
    app.prefs.overwrite = true;
    let mut harness = start(app);
    macro_rules! wait_for {
        ($condition:expr) => {{
            let deadline = Instant::now() + Duration::from_secs(5);
            while !($condition) && Instant::now() < deadline {
                harness.step();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                $condition,
                "timed out waiting for {}",
                stringify!($condition)
            );
        }};
    }
    harness.get_by_label("Connect").click();
    wait_for!(harness
        .state()
        .conns
        .first()
        .is_some_and(|tab| tab.remote.is_some() && !tab.remote_loading));
    harness.get_by_label("Compare folders").click();
    wait_for!(
        matches!(
            &harness.state().dialog,
            Some(Dialog::Compare(FolderComparison {
                state: ComparisonState::Ready(_),
                ..
            }))
        ) && harness.query_by_label("Size differs").is_some()
    );
    assert!(harness.query_by_label("Local newer").is_some());
    assert!(harness
        .query_by_role_and_label(Role::CheckBox, "same.txt")
        .is_none());
    assert!(harness
        .query_by_role_and_label(Role::CheckBox, "folder-only")
        .is_none());
    assert!(harness.get_by_label("Queue uploads").is_disabled());

    harness
        .get_by_role_and_label(Role::CheckBox, "upload.txt")
        .click();
    harness.step();
    assert!(harness.get_by_label("Queue downloads").is_disabled());
    harness.get_by_label("Queue uploads").click();
    wait_for!(std::fs::read(server.root.join("upload.txt")).is_ok_and(|bytes| bytes == b"upload"));
    assert!(!local.join("download.txt").exists());

    harness.get_by_label("Compare folders").click();
    wait_for!(
        matches!(
            &harness.state().dialog,
            Some(Dialog::Compare(FolderComparison {
                state: ComparisonState::Ready(_),
                ..
            }))
        ) && harness
            .query_by_role_and_label(Role::CheckBox, "download.txt")
            .is_some()
    );
    harness
        .get_by_role_and_label(Role::CheckBox, "download.txt")
        .click();
    harness.step();
    harness.get_by_label("Queue downloads").click();
    wait_for!(std::fs::read(local.join("download.txt")).is_ok_and(|bytes| bytes == b"download"));

    harness.get_by_label("Compare folders").click();
    wait_for!(
        matches!(
            &harness.state().dialog,
            Some(Dialog::Compare(FolderComparison {
                state: ComparisonState::Ready(_),
                ..
            }))
        ) && harness.query_by_label("Size differs").is_some()
    );
    harness
        .get_by_role_and_label(Role::CheckBox, "report.txt")
        .click();
    harness.step();
    harness.get_by_label("Queue uploads").click();
    wait_for!(harness.query_by_label("Replace").is_some());
    assert_eq!(
        std::fs::read(server.root.join("report.txt")).unwrap(),
        b"old"
    );
}

#[test]
fn resolves_upload_and_download_conflicts_without_blocking_other_files() {
    let _guard = crate::test_support::lock();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(crate::test_support::start());
    let local = server.root.join("local");
    std::fs::create_dir(&local).unwrap();
    for name in [
        "replace.txt",
        "keep.txt",
        "skip.txt",
        "changed.txt",
        "batch-a.txt",
        "batch-b.txt",
        "batch-c.txt",
        "separate.txt",
    ] {
        std::fs::write(local.join(name), b"local").unwrap();
        std::fs::write(server.root.join(name), b"remote").unwrap();
    }
    std::fs::write(local.join("unrelated.txt"), b"other").unwrap();

    let mut site = server.site.clone();
    site.local_dir = local.to_string_lossy().into_owned();
    let mut app = App::test_instance();
    app.prefs.max_concurrent = 1;
    app.prefs.clear_completed = false;
    app.sites.push(site);
    app.sites_sel = Some(0);
    let mut harness = start(app);
    macro_rules! wait_for {
        ($condition:expr) => {{
            let deadline = Instant::now() + Duration::from_secs(5);
            while !($condition) && Instant::now() < deadline {
                harness.step();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                $condition,
                "timed out waiting for {}",
                stringify!($condition)
            );
            harness.step();
        }};
    }
    harness.get_by_label("Connect").click();
    wait_for!(harness
        .state()
        .conns
        .first()
        .is_some_and(|tab| tab.remote.is_some() && !tab.remote_loading));
    let remote = harness.state().conns[0].remote.clone().unwrap();

    harness.state_mut().start_upload(
        0,
        remote.clone(),
        &["replace.txt".into(), "unrelated.txt".into()],
    );
    wait_for!(
        harness.query_by_label("Replace").is_some() && server.root.join("unrelated.txt").exists()
    );
    assert_eq!(
        std::fs::read(server.root.join("replace.txt")).unwrap(),
        b"remote"
    );
    harness.state_mut().save_state();
    let saved = session::load_queue();
    assert!(saved
        .iter()
        .any(|job| job.remote_path == "/replace.txt" && !job.overwrite));
    harness.get_by_label("Replace").click();
    wait_for!(std::fs::read(server.root.join("replace.txt")).unwrap() == b"local");

    harness.state_mut().start_download(
        0,
        remote.clone(),
        &["/keep.txt".into(), "/skip.txt".into()],
    );
    wait_for!(harness.query_by_label("Keep both").is_some());
    let transfer = harness
        .state()
        .queue
        .transfers
        .iter()
        .find(|t| t.status == TStatus::Conflict)
        .unwrap();
    let copy = local.join(copy_name(
        transfer.job.local_path.file_name().unwrap(),
        transfer.id,
    ));
    harness.get_by_label("Keep both").click();
    wait_for!(copy.exists() && harness.query_by_label("Skip").is_some());
    harness.get_by_label("Skip").click();
    wait_for!(harness
        .state()
        .queue
        .transfers
        .iter()
        .any(|t| t.status == TStatus::Skipped));
    assert_eq!(std::fs::read(copy).unwrap(), b"remote");
    assert_eq!(std::fs::read(local.join("keep.txt")).unwrap(), b"local");
    assert_eq!(std::fs::read(local.join("skip.txt")).unwrap(), b"local");

    harness
        .state_mut()
        .start_download(0, remote.clone(), &["/changed.txt".into()]);
    wait_for!(harness.query_by_label("Replace").is_some());
    let changed = local.join("changed.txt");
    std::fs::write(&changed, b"updated after conflict").unwrap();
    harness.get_by_label("Replace").click();
    wait_for!(harness
        .state()
        .queue
        .transfers
        .iter()
        .any(|t| t.status == TStatus::Failed));
    assert_eq!(std::fs::read(changed).unwrap(), b"updated after conflict");
    assert!(std::fs::read_dir(&local).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".sftpr-")
    }));
    harness.state_mut().queue.paused = true;
    harness.state_mut().start_download(
        0,
        remote.clone(),
        &[
            "batch-a.txt".into(),
            "batch-b.txt".into(),
            "batch-c.txt".into(),
        ],
    );
    wait_for!(
        harness
            .state()
            .queue
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Queued)
            .count()
            == 3
    );
    {
        let app = harness.state_mut();
        app.prefs.max_concurrent = 2;
        app.queue.paused = false;
        app.pump();
        app.queue.paused = true;
    }
    wait_for!(
        harness
            .state()
            .queue
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Conflict)
            .count()
            == 2
    );
    harness.state_mut().save_state();
    let saved = session::load_queue();
    assert_eq!(saved.len(), 3);
    assert!(saved[0].batch_id.is_some());
    assert!(saved.iter().all(|job| job.batch_id == saved[0].batch_id));
    assert!(harness
        .query_by_label("Apply to remaining conflicts in this batch")
        .is_some());
    harness
        .get_by_label("Apply to remaining conflicts in this batch")
        .click();
    harness.run_steps(2);
    harness.get_by_label("Skip").click();
    harness.run_steps(2);
    let app = harness.state_mut();
    app.queue.paused = false;
    app.prefs.max_concurrent = 1;
    app.pump();
    app.start_download(0, remote.clone(), &["separate.txt".into()]);
    wait_for!(harness
        .state()
        .queue
        .transfers
        .iter()
        .any(|t| t.job.remote_path == "/separate.txt" && t.status == TStatus::Conflict));
    for name in ["/batch-a.txt", "/batch-b.txt", "/batch-c.txt"] {
        assert!(harness
            .state()
            .queue
            .transfers
            .iter()
            .any(|t| t.job.remote_path == name && t.status == TStatus::Skipped));
    }
    std::fs::write(server.root.join("reconnect.txt"), b"after reconnect").unwrap();
    harness.state_mut().queue.paused = true;
    harness
        .state_mut()
        .start_download(0, remote.clone(), &["reconnect.txt".into()]);
    wait_for!(harness
        .state()
        .queue
        .transfers
        .iter()
        .any(|t| t.job.remote_path == "/reconnect.txt" && t.status == TStatus::Queued));
    harness.state().rt.block_on(remote.disconnect_for_test());
    let app = harness.state_mut();
    app.queue.paused = false;
    app.pump();
    wait_for!(harness
        .state()
        .queue
        .transfers
        .iter()
        .any(|t| t.job.remote_path == "/reconnect.txt" && t.status == TStatus::Done));
    assert_eq!(
        std::fs::read(local.join("reconnect.txt")).unwrap(),
        b"after reconnect"
    );
    assert!(!Arc::ptr_eq(
        &remote,
        harness.state().conns[0].remote.as_ref().unwrap()
    ));
}

#[test]
fn failed_transfers_remove_partial_destinations() {
    let _guard = crate::test_support::lock();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(crate::test_support::start());
    let local_dir = server.root.join("local");
    std::fs::create_dir_all(&local_dir).unwrap();
    std::fs::write(local_dir.join("ok.txt"), b"ok").unwrap();
    std::fs::write(local_dir.join("failwrite.txt"), b"payload").unwrap();
    std::fs::write(server.root.join("failread.bin"), b"remote").unwrap();

    let mut site = server.site.clone();
    site.local_dir = local_dir.to_string_lossy().into_owned();
    let mut app = App::test_instance();
    app.sites.push(site);
    app.sites_sel = Some(0);
    let mut harness = start(app);
    harness.get_by_label("Connect").click();
    for _ in 0..100 {
        harness.step();
        std::thread::sleep(std::time::Duration::from_millis(20));
        if harness
            .state()
            .conns
            .first()
            .map(|c| c.remote.is_some() && !c.remote_loading)
            .unwrap_or(false)
        {
            break;
        }
    }
    let remote = harness.state().conns[0].remote.clone().expect("connected");
    harness
        .state_mut()
        .start_upload(0, remote.clone(), &["ok.txt".to_string()]);
    let fail_dir = server.root.join("failwrite");
    std::fs::create_dir(&fail_dir).unwrap();
    harness.state_mut().navigate_remote(0, "/failwrite".into());
    harness
        .state_mut()
        .start_upload(0, remote.clone(), &["failwrite.txt".to_string()]);
    harness.state_mut().navigate_remote(0, "/".into());
    harness
        .state_mut()
        .start_download(0, remote, &["/failread.bin".to_string()]);

    for _ in 0..200 {
        harness.step();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let state = harness.state();
        if !state.queue.transfers.is_empty()
            && state.queue.transfers.iter().all(|t| {
                !matches!(
                    t.status,
                    TStatus::Queued | TStatus::Active | TStatus::Conflict
                )
            })
        {
            break;
        }
    }
    let statuses: Vec<&str> = harness
        .state()
        .queue
        .transfers
        .iter()
        .map(|t| match t.status {
            TStatus::Done => "done",
            TStatus::Failed => "failed",
            TStatus::Cancelled => "cancelled",
            TStatus::Queued => "queued",
            TStatus::Active => "active",
            TStatus::Conflict => "conflict",
            TStatus::Skipped => "skipped",
        })
        .collect();
    assert_eq!(statuses.iter().filter(|s| **s == "done").count(), 1);
    assert_eq!(statuses.iter().filter(|s| **s == "failed").count(), 2);
    assert_eq!(std::fs::read(server.root.join("ok.txt")).unwrap(), b"ok");
    assert!(
        std::fs::read_dir(fail_dir).unwrap().next().is_none(),
        "partial upload left behind: {statuses:?}"
    );
    assert!(
        !local_dir.join("failread.bin").exists(),
        "partial download left behind: {statuses:?}"
    );
}

#[test]
fn restores_a_checkpointed_download_on_app_restart() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(crate::test_support::start());
    let local_dir = server.root.join("local");
    std::fs::create_dir_all(&local_dir).unwrap();

    let mut site = server.site.clone();
    site.local_dir = local_dir.to_string_lossy().into_owned();
    let mut app = App::test_instance();
    app.sites.push(site.clone());
    app.sites_sel = Some(0);
    let mut harness = start(app);
    harness.get_by_label("Connect").click();
    for _ in 0..100 {
        harness.step();
        std::thread::sleep(std::time::Duration::from_millis(20));
        if harness
            .state()
            .conns
            .first()
            .map(|c| c.remote.is_some() && !c.remote_loading)
            .unwrap_or(false)
        {
            break;
        }
    }
    let tab = &harness.state().conns[0];
    let conn = tab.id;
    let remote = tab.remote.clone().expect("connected");
    let destination = local_dir.join("interrupted.bin");
    let token = remote::new_resume_id().unwrap();

    let payload = b"first and remaining data";
    std::fs::write(server.root.join("interrupted.bin"), payload).unwrap();
    let job = Job {
        conn,
        direction: Direction::Download,
        remote_path: "/interrupted.bin".into(),
        local_path: destination.clone(),
        size: payload.len() as u64,
        overwrite: false,
        site_name: "test".into(),
        host: "127.0.0.1".into(),
        user: "test".into(),
        batch_id: 1,
        batch_label: "test".into(),
        resume_id: Some(token),
        remote,
    };
    let stage = rt.block_on(remote::stage_download_for_test(&job, &payload[..5]));
    harness.state_mut().queue.transfers.push(Transfer {
        id: 99,
        job,
        status: TStatus::Active,
        done: 5,
        speed: 0.0,
        error: None,
        cancel: Arc::new(AtomicBool::new(false)),
        started: None,
        retries: 0,
        conflict: None,
        replacement: None,
        copy_requested: false,
    });
    harness.state_mut().save_state();

    let queued = crate::session::load_queue();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].direction, "download");
    assert_eq!(queued[0].remote_path, "/interrupted.bin");
    assert_eq!(queued[0].resume_id, Some(token));
    assert!(!destination.exists());
    drop(harness);

    let mut restarted = App::test_instance();
    restarted.sites.push(site);
    restarted.prefs.session_restore = "never".into();
    restarted.prefs.clear_completed = false;
    restarted.startup();
    let mut harness = Harness::builder()
        .with_size([1280.0, 800.0])
        .build_state(|ctx, app| app.ui(ctx), restarted);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !harness
        .state()
        .queue
        .transfers
        .iter()
        .any(|t| t.status == TStatus::Done)
        && Instant::now() < deadline
    {
        harness.step();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(std::fs::read(destination).unwrap(), payload);
    assert_eq!(
        harness.state().queue.transfers[0].job.resume_id,
        Some(token)
    );
    assert!(!stage.exists());
}

#[test]
fn drag_and_drop_uploads_file() {
    let _guard = crate::test_support::lock();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(crate::test_support::start());
    let local_dir = server.root.join("local");
    std::fs::create_dir_all(&local_dir).unwrap();
    std::fs::write(local_dir.join("upload.txt"), b"payload").unwrap();

    let mut site = server.site.clone();
    site.local_dir = local_dir.to_string_lossy().into_owned();
    let mut app = App::test_instance();
    app.sites.push(site);
    app.sites_sel = Some(0);
    let mut harness = start(app);
    harness.get_by_label("Connect").click();
    for _ in 0..100 {
        harness.step();
        std::thread::sleep(std::time::Duration::from_millis(20));
        if harness
            .state()
            .conns
            .first()
            .map(|c| c.remote.is_some() && !c.remote_loading)
            .unwrap_or(false)
        {
            break;
        }
    }
    assert!(harness.state().conns[0].remote.is_some());

    let rect = harness
        .get_by_label("upload.txt")
        .raw_bounds()
        .expect("bounds");
    let y = ((rect.y0 + rect.y1) / 2.0) as f32;
    let modifiers = egui::Modifiers::default();
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(egui::Pos2::new(200.0, y)));
    harness.step();
    harness.input_mut().events.push(egui::Event::PointerButton {
        pos: egui::Pos2::new(200.0, y),
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers,
    });
    harness.step();
    for x in [240.0, 400.0, 700.0, 820.0] {
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(egui::Pos2::new(x, 300.0)));
        harness.step();
    }
    harness.input_mut().events.push(egui::Event::PointerButton {
        pos: egui::Pos2::new(820.0, 300.0),
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers,
    });
    harness.step();

    let remote_file = server.root.join("upload.txt");
    for _ in 0..100 {
        harness.step();
        std::thread::sleep(std::time::Duration::from_millis(20));
        if std::fs::read(&remote_file).is_ok_and(|data| data == b"payload") {
            break;
        }
    }
    assert_eq!(std::fs::read(&remote_file).unwrap(), b"payload");
}

#[test]
fn drag_and_drop_uploads_directory_tree() {
    let _guard = crate::test_support::lock();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(crate::test_support::start());
    let local_dir = server.root.join("local");
    std::fs::create_dir_all(local_dir.join("tree/sub")).unwrap();
    std::fs::create_dir_all(local_dir.join("tree/empty")).unwrap();
    std::fs::write(local_dir.join("tree/a.txt"), b"a").unwrap();
    std::fs::write(local_dir.join("tree/sub/b.txt"), b"b").unwrap();

    let mut site = server.site.clone();
    site.local_dir = local_dir.to_string_lossy().into_owned();
    let mut app = App::test_instance();
    app.sites.push(site);
    app.sites_sel = Some(0);
    let mut harness = start(app);
    harness.get_by_label("Connect").click();
    for _ in 0..100 {
        harness.step();
        std::thread::sleep(std::time::Duration::from_millis(20));
        if harness
            .state()
            .conns
            .first()
            .map(|c| c.remote.is_some() && !c.remote_loading)
            .unwrap_or(false)
        {
            break;
        }
    }
    assert!(harness.state().conns[0].remote.is_some());

    let rect = harness.get_by_label("[tree]").raw_bounds().expect("bounds");
    let y = ((rect.y0 + rect.y1) / 2.0) as f32;
    let modifiers = egui::Modifiers::default();
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(egui::Pos2::new(200.0, y)));
    harness.step();
    harness.input_mut().events.push(egui::Event::PointerButton {
        pos: egui::Pos2::new(200.0, y),
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers,
    });
    harness.step();
    for x in [240.0, 400.0, 700.0, 820.0] {
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(egui::Pos2::new(x, 300.0)));
        harness.step();
    }
    harness.input_mut().events.push(egui::Event::PointerButton {
        pos: egui::Pos2::new(820.0, 300.0),
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers,
    });
    harness.step();

    let a = server.root.join("tree/a.txt");
    let b = server.root.join("tree/sub/b.txt");
    for _ in 0..150 {
        harness.step();
        std::thread::sleep(std::time::Duration::from_millis(20));
        if harness
            .state()
            .queue
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Done)
            .count()
            >= 2
        {
            break;
        }
    }
    assert_eq!(std::fs::read(&a).unwrap(), b"a");
    assert_eq!(std::fs::read(&b).unwrap(), b"b");
    assert!(server.root.join("tree/empty").is_dir());

    // Post-transfer refreshes keep requesting repaints, so settle by
    // stepping rather than waiting for `run` to quiesce.
    for _ in 0..20 {
        harness.step();
        if harness.query_by_label_contains("2/2 files").is_some() {
            break;
        }
    }
    assert!(harness.query_by_label("Upload → /").is_some());
    assert!(harness.query_by_label_contains("2/2 files").is_some());
}

#[test]
fn close_dialog_reports_sessions_not_completed_transfers() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab(&mut app);
    app.prefs.session_restore = "ask".into();
    app.dialog = Some(Dialog::CloseConfirm);
    assert!(app.exit_confirmation_needed());

    let harness = start(app);
    assert!(harness.query_by_label("Quit sftpr?").is_some());
    assert!(harness
        .query_all_by_value("1 open SFTP session(s).")
        .next()
        .is_some());
    let text = format!("{harness:?}");
    assert!(!text.contains("transfer(s) are still unfinished"));
    assert!(!text.contains("Queued transfers"));

    let mut quiet = App::test_instance();
    test_tab(&mut quiet);
    quiet.prefs.session_restore = "always".into();
    assert!(!quiet.exit_confirmation_needed());
}

#[test]
fn connection_results_only_affect_the_matching_password_save() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    app.terms.push(TermTab::new(1, Site::default()));
    for (id, name) in [(2, "first"), (3, "second"), (4, "failed")] {
        let site = Site {
            name: name.into(),
            ..Site::default()
        };
        app.terms.push(TermTab::new(id, site.clone()));
        app.sites.push(site);
        app.pending_passwords.insert(
            id,
            PendingPassword {
                site_name: name.into(),
                password: format!("password-{id}"),
            },
        );
    }
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    for event in [
        Event::TerminalOpened {
            term: 1,
            input: TermInput::Ssh(tx.clone()),
        },
        Event::TerminalError {
            term: 4,
            err: "connection failed".into(),
        },
        Event::TerminalOpened {
            term: 3,
            input: TermInput::Ssh(tx.clone()),
        },
        Event::TerminalOpened {
            term: 2,
            input: TermInput::Ssh(tx),
        },
    ] {
        app.tx.send(event).unwrap();
    }
    app.drain_events();
    let (sites, _, _) = config::load();
    assert_eq!(sites[0].password, "password-2");
    assert_eq!(sites[1].password, "password-3");
    assert!(sites[2].password.is_empty());
    assert!(app.pending_passwords.is_empty());
}

#[test]
fn auth_failure_prompts_and_saves_new_password() {
    let _guard = crate::test_support::lock();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(crate::test_support::start());
    let mut site = server.site.clone();
    site.password = "wrong".into();
    let mut app = App::test_instance();
    app.sites.push(site);
    app.sites_sel = Some(0);
    let mut harness = start(app);
    harness.get_by_label("Connect").click();

    let mut prompted = false;
    for _ in 0..100 {
        harness.step();
        std::thread::sleep(std::time::Duration::from_millis(20));
        if harness.state().password_prompt.is_some() {
            prompted = true;
            break;
        }
    }
    assert!(prompted, "authentication prompt did not appear");
    assert_eq!(harness.state().conns[0].status, "Authentication failed");

    let input = harness.get_by_role(Role::PasswordInput);
    input.type_text("test");
    harness.run();
    let connects: Vec<_> = harness.get_all_by_label("Connect").collect();
    connects.last().expect("dialog Connect").click();

    let mut connected = false;
    for _ in 0..100 {
        harness.step();
        std::thread::sleep(std::time::Duration::from_millis(20));
        if harness
            .state()
            .conns
            .first()
            .map(|c| c.remote.is_some() && !c.remote_loading)
            .unwrap_or(false)
        {
            connected = true;
            break;
        }
    }
    assert!(connected, "retry did not connect");
    assert!(harness.state().password_prompt.is_none());
    assert_eq!(harness.state().sites[0].password, "test");
    let (sites, _, _) = config::load();
    assert_eq!(sites[0].password, "test");
}

#[test]
fn drag_from_local_to_remote_is_tracked() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab(&mut app);
    app.conns[0].focus = Side::Local;
    let local = PathBuf::from(&app.conns[0].local_path);
    std::fs::write(local.join("drag.txt"), b"x").unwrap();
    app.refresh_local(0);

    let mut harness = start(app);
    let rect = harness
        .get_by_label("drag.txt")
        .raw_bounds()
        .expect("bounds");
    let y = ((rect.y0 + rect.y1) / 2.0) as f32;
    let modifiers = egui::Modifiers::default();

    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(egui::Pos2::new(200.0, y)));
    harness.step();
    harness.input_mut().events.push(egui::Event::PointerButton {
        pos: egui::Pos2::new(200.0, y),
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers,
    });
    harness.step();
    for x in [240.0, 400.0, 700.0, 820.0] {
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(egui::Pos2::new(x, 300.0)));
        harness.step();
    }

    let drag = harness.state().drag.as_ref().expect("drag tracked");
    assert_eq!(drag.side, Side::Local);
    assert_eq!(drag.names, vec!["drag.txt"]);
    assert_eq!(
        harness.state().hover_pane,
        Some((harness.state().conns[0].id, Side::Remote))
    );

    harness.input_mut().events.push(egui::Event::PointerButton {
        pos: egui::Pos2::new(820.0, 300.0),
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers,
    });
    harness.step();
    harness.run();
    assert!(harness.state().drag.is_none());
}

#[test]
fn history_dialog_exports_file() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    history::clear();
    history::log(HistoryEntry {
        timestamp: "2026-01-01T00:00:00+00:00".into(),
        epoch: 0.0,
        source_path: "/src".into(),
        destination_path: "/dst".into(),
        direction: "upload".into(),
        hostname: "h".into(),
        username: "u".into(),
        file_size: 4,
        status: "success".into(),
        error_message: None,
        duration: None,
    });
    let out = config::config_dir().join("export.json");
    std::fs::create_dir_all(config::config_dir()).unwrap();
    let mut harness = start(App::test_instance());
    harness.get_by_label("History").click();
    harness.run();
    harness.state_mut().export_path = out.to_string_lossy().into_owned();
    harness.get_by_label("Export").click();
    harness.run();
    let text = std::fs::read_to_string(&out).expect("export written");
    assert!(text.contains("/src"));
}

#[test]
fn view_edit_opens_local_file() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab(&mut app);
    app.conns[0].focus = Side::Local;
    let local = PathBuf::from(&app.conns[0].local_path);
    std::fs::write(local.join("notes.txt"), b"hello editor").unwrap();
    app.refresh_local(0);
    app.conns[0].local_sel.insert("notes.txt".into());

    let mut harness = start(app);
    let views: Vec<_> = harness.get_all_by_label("View").collect();
    views.last().expect("toolbar View").click();
    harness.run();
    assert!(harness.query_by_label("View/Edit notes.txt").is_some());
    assert!(harness.query_all_by_value("hello editor").next().is_some());
}

#[test]
fn settings_context_menu_visibility_toggle() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut harness = start(App::test_instance());
    harness.get_by_label("View").click();
    harness.run();
    harness.get_by_label("Settings...").click();
    harness.run();
    harness.get_by_label("Open").click();
    harness.run();
    assert!(harness
        .state()
        .prefs
        .hidden_menu
        .iter()
        .any(|id| id == "open"));
}

#[test]
fn decode_preview_image_handles_png_and_garbage() {
    let png = test_png();
    let decoded = decode_preview_image(&png).expect("png");
    assert_eq!(decoded.size, [3, 2]);
    assert!(decode_preview_image(b"not an image").is_err());
}

#[test]
fn preview_decodes_image_in_background() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab(&mut app);
    app.prefs.preview_visible = true;
    let local = PathBuf::from(&app.conns[0].local_path);
    std::fs::write(local.join("pic.png"), test_png()).unwrap();

    let mut harness = start(app);
    harness.state_mut().start_preview(0, Side::Local, "pic.png");
    for _ in 0..100 {
        harness.step();
        std::thread::sleep(std::time::Duration::from_millis(10));
        if harness.state().conns[0].preview.texture.is_some() {
            break;
        }
    }
    let preview = &harness.state().conns[0].preview;
    assert!(
        preview.texture.is_some(),
        "preview failed: {}",
        preview.error
    );
    assert!(preview.error.is_empty());
    assert_eq!(preview.texture.as_ref().unwrap().size(), [3, 2]);
}

fn test_png() -> Vec<u8> {
    let image = image::RgbaImage::from_pixel(3, 2, image::Rgba([9, 8, 7, 255]));
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(image)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    png
}

#[test]
fn editor_close_warns_about_unsaved_changes() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab(&mut app);
    app.conns[0].focus = Side::Local;
    let local = PathBuf::from(&app.conns[0].local_path);
    std::fs::write(local.join("notes.txt"), b"hello editor").unwrap();
    app.refresh_local(0);
    app.conns[0].local_sel.insert("notes.txt".into());
    let mut harness = start(app);

    let views: Vec<_> = harness.get_all_by_label("View").collect();
    views.last().expect("toolbar View").click();
    harness.run();
    assert!(harness.state().file_editor.is_some());

    harness.state_mut().file_editor.as_mut().unwrap().dirty = true;
    harness.run();
    harness.get_by_label("Close").click();
    harness.run();
    assert!(harness.query_by_label_contains("Unsaved changes").is_some());
    assert!(harness.state().file_editor.is_some());

    let closes: Vec<_> = harness.get_all_by_label("Close").collect();
    closes.last().expect("dialog Close").click();
    harness.run();
    assert!(harness.state().file_editor.is_none());
}

#[test]
fn ctrl_p_toggles_preview() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab(&mut app);
    let mut harness = start(app);
    harness.press_key_modifiers(egui::Modifiers::CTRL, egui::Key::P);
    harness.run();
    assert!(harness.state().prefs.preview_visible);
}

#[test]
fn ctrl_w_closes_tab() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab(&mut app);
    let mut harness = start(app);
    harness.press_key_modifiers(egui::Modifiers::CTRL, egui::Key::W);
    harness.run();
    assert!(harness.state().conns.is_empty());
    assert_eq!(harness.state().view, View::Sites);
}

#[test]
fn f2_opens_rename_dialog() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    test_tab(&mut app);
    app.conns[0].focus = Side::Local;
    app.conns[0].local_sel.insert("anything".into());
    let mut harness = start(app);
    harness.press_key(egui::Key::F2);
    harness.run();
    assert!(matches!(
        harness.state().dialog,
        Some(Dialog::Input {
            kind: InputKind::Rename(Side::Local, _),
            ..
        })
    ));
}

#[test]
fn settings_toolbar_reorder_and_reset() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut harness = start(App::test_instance());
    harness.get_by_label("View").click();
    harness.run();
    harness.get_by_label("Settings...").click();
    harness.run();

    let downs: Vec<_> = harness.get_all_by_label("Down").collect();
    assert!(downs.len() >= 2);
    downs[0].click();
    harness.run();
    assert_eq!(harness.state().prefs.toolbar[0].id, "upload");
    assert_eq!(harness.state().prefs.toolbar[1].id, "refresh");

    harness.get_by_label("Reset toolbar").click();
    harness.run();
    assert_eq!(harness.state().prefs.toolbar[0].id, "refresh");
}

#[test]
fn terminal_tab_renders_output() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut app = App::test_instance();
    let site = Site {
        name: "term".into(),
        host: "example.org".into(),
        connection_type: "SSH Terminal".into(),
        ..Default::default()
    };
    let mut tab = TermTab::new(1, site);
    tab.output = "$ echo hello\nhello".into();
    tab.status = "Closed".into();
    app.terms.push(tab);
    app.view = View::Term(0);

    let harness = start(app);
    assert!(harness.query_by_label("term").is_some());
    assert!(harness.query_by_value("$ echo hello\nhello").is_some());
}

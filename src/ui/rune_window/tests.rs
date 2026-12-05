use super::*;

#[test]
fn sizes_read_in_their_unit() {
    assert_eq!(size_label(0), "0 B");
    assert_eq!(size_label(1023), "1023 B");
    assert_eq!(size_label(1536), "1.5 KB");
    assert_eq!(size_label(5 * 1024 * 1024), "5.0 MB");
}

/// A state that touches no config on disk and speaks to no server.
fn blank() -> State {
    let (tx, rx) = channel();
    State {
        sites: Vec::new(),
        prefs: Prefs::default(),
        site_sel: 0,
        tabs: Vec::new(),
        active_tab: None,
        focus: Side::Remote,
        sheet: None,
        confirm_quit: false,
        sheet_queue: VecDeque::new(),
        password: TextEdit::default(),
        input: TextEdit::default(),
        site_form: SiteForm::default(),
        editor: EditorForm::default(),
        pending_password: None,
        pending: Vec::new(),
        paused: false,
        show_hidden: false,
        show_preview: true,
        term: None,
        show_term: false,
        sort: SortKey::Name,
        sort_asc: true,
        preview: Preview::default(),
        status: String::new(),
        rx,
        tx,
        rt: Runtime::new().expect("tokio runtime"),
        conns: 0,
        ids: 0,
        batches: 0,
        in_flight_ops: 0,
        walks: Vec::new(),
        batch_conflicts: HashMap::new(),
        queue: Vec::new(),
    }
}

#[test]
fn a_refused_host_key_drops_the_connection() {
    let mut state = blank();
    state.set_single_tab(Tab::new(1, 0, Site::default(), PathBuf::from("/")));
    let (reply, mut answer) = oneshot::channel();
    state.sheet = Some(Sheet::HostKey {
        conn: 1,
        host: "host.example".into(),
        fingerprint: "SHA256:abc".into(),
        changed: false,
        reply: Some(reply),
    });
    state.answer_host_key(false);
    assert!(state.tab().is_none(), "the pending session is dropped");
    assert_eq!(
        answer.try_recv().ok(),
        Some(false),
        "and the waiter is told"
    );
}

#[test]
fn a_refused_host_key_only_closes_the_connection_that_asked() {
    let mut state = blank();
    state.set_single_tab(Tab::new(1, 0, Site::default(), PathBuf::from("/")));
    state.term = Some(Term::new(9, "shell".into()));
    let (reply, mut answer) = oneshot::channel();
    state.sheet = Some(Sheet::HostKey {
        conn: 9,
        host: "host.example".into(),
        fingerprint: "SHA256:abc".into(),
        changed: false,
        reply: Some(reply),
    });
    state.answer_host_key(false);
    assert!(state.term.is_none(), "the shell that asked is closed");
    assert!(state.tab().is_some(), "the browser keeps its session");
    assert_eq!(
        answer.try_recv().ok(),
        Some(false),
        "and the waiter is told"
    );
}

#[test]
fn opening_a_folder_walks_into_it() {
    let mut state = blank();
    demo(&mut state);
    state.tab_mut().unwrap().local_entries = entries(&[("sub", true, 0)]);
    state.open(Side::Local, 0);
    let tab = state.tab().unwrap();
    assert!(tab.local_dir.ends_with("sub"), "{:?}", tab.local_dir);
}

#[test]
fn a_saved_queue_waits_for_its_site() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut state = blank();
    state.pending = vec![PendingJob {
        site_name: "demo".into(),
        direction: "download".into(),
        remote_path: "/srv/www/notes.txt".into(),
        local_path: "/home/me/projects/notes.txt".into(),
        size: 1_536,
        overwrite: false,
        batch_id: Some(4),
        resume_id: None,
    }];
    state.persist_queue();
    let saved = session::load_queue();
    assert_eq!(saved.len(), 1, "the row is on disk");
    assert_eq!(saved[0].remote_path, "/srv/www/notes.txt");
    assert_eq!(saved[0].batch_id, Some(4));
    assert_eq!(saved[0].direction, "download");

    state.pending.clear();
    state.persist_queue();
    assert!(
        session::load_queue().is_empty(),
        "an empty queue clears the file"
    );
}

#[test]
fn a_comparison_names_what_each_side_is_missing() {
    let local = entries(&[
        ("same.txt", false, 5),
        ("bigger.txt", false, 9),
        ("here", true, 0),
    ]);
    let remote = entries(&[
        ("same.txt", false, 5),
        ("bigger.txt", false, 3),
        ("there", true, 0),
    ]);
    let found = compare(&local, &remote);
    assert_eq!(found.only_local, vec!["here".to_string()]);
    assert_eq!(found.only_remote, vec!["there".to_string()]);
    assert_eq!(found.differs, vec!["bigger.txt".to_string()]);
    assert_eq!(found.same, 1);
    assert_eq!(
        found.to_local(),
        vec!["there".to_string(), "bigger.txt".to_string()],
        "a download takes what the server has and what differs"
    );
    assert_eq!(
        found.to_remote(),
        vec!["here".to_string(), "bigger.txt".to_string()],
        "and an upload the other way"
    );
    assert!(found.detail().contains("only there: there"));
}

#[test]
fn matching_folders_say_so() {
    let rows = entries(&[("a", true, 0), ("b.txt", false, 7)]);
    let found = compare(&rows, &rows);
    assert_eq!(found.same, 2);
    assert!(found.to_local().is_empty() && found.to_remote().is_empty());
    assert_eq!(found.detail(), "The two folders match.");
}

#[test]
fn shell_keys_become_terminal_bytes() {
    let bytes = |key: Key| term_bytes(&KeyEvent::from(key));
    assert_eq!(bytes(Key::Enter), Some(b"\r".to_vec()));
    assert_eq!(bytes(Key::Backspace), Some(vec![0x7f]));
    assert_eq!(bytes(Key::Up), Some(b"\x1b[A".to_vec()));
    assert_eq!(bytes(Key::Delete), Some(b"\x1b[3~".to_vec()));
    assert_eq!(bytes(Key::Function(1)), Some(b"\x1bOP".to_vec()));
    assert_eq!(
        bytes(Key::Function(9)),
        None,
        "unmapped function keys type nothing"
    );
    assert_eq!(bytes(Key::Command('c')), Some(vec![3]), "Ctrl-C is ETX");
    assert_eq!(bytes(Key::Text("hi".into())), Some(b"hi".to_vec()));
}

#[test]
fn a_shell_keeps_its_tail_without_escapes() {
    let mut term = Term::new(1, "t".into());
    term.append(b"\x1b[31mred\x1b[0m\r\nline");
    assert_eq!(term.output, "red\nline");

    let flood = "x".repeat(TERM_LIMIT + 100);
    term.append(flood.as_bytes());
    assert!(term.output.len() <= TERM_LIMIT, "the buffer is capped");
}

#[test]
fn marks_follow_ctrl_and_shift_presses() {
    let mut state = blank();
    demo(&mut state);
    state.tab_mut().unwrap().remote_entries =
        entries(&[("a", false, 1), ("b", false, 2), ("c", true, 0)]);

    state.row_press(Side::Remote, 0, Mods::default());
    assert_eq!(state.selected(Side::Remote), Some(0));
    assert_eq!(
        state.targets(Side::Remote),
        vec!["a".to_string()],
        "with nothing marked, an action takes the selection"
    );

    state.row_press(
        Side::Remote,
        0,
        Mods {
            ctrl: true,
            ..Default::default()
        },
    );
    state.row_press(
        Side::Remote,
        1,
        Mods {
            ctrl: true,
            ..Default::default()
        },
    );
    assert_eq!(
        state.targets(Side::Remote),
        vec!["a".to_string(), "b".to_string()],
        "Ctrl adds a row to the action set"
    );

    state.row_press(
        Side::Remote,
        2,
        Mods {
            shift: true,
            ..Default::default()
        },
    );
    assert_eq!(
        state.targets(Side::Remote),
        vec!["b".to_string(), "c".to_string()],
        "Shift marks the range from the selection"
    );

    state.row_press(
        Side::Remote,
        1,
        Mods {
            ctrl: true,
            ..Default::default()
        },
    );
    assert_eq!(
        state.targets(Side::Remote),
        vec!["c".to_string()],
        "and Ctrl takes one away"
    );
}

#[test]
fn the_scheduler_keeps_one_writer_per_file() {
    let rows = [
        (1, Status::Active, "/local/a"),
        (2, Status::Queued, "/local/a"),
        (3, Status::Queued, "/local/b"),
        (4, Status::Queued, "/local/c"),
    ];
    assert_eq!(
        ready(&rows, 2),
        vec![3],
        "the limit holds, and a file already open is skipped"
    );
    assert_eq!(ready(&rows, 3), vec![3, 4], "room for two more runs two");
    let mut conflict = rows;
    conflict[0].1 = Status::Conflict;
    assert_eq!(
        ready(&conflict, 1),
        vec![3],
        "a conflict reserves its destination but releases its slot"
    );
    assert_eq!(
        ready(&rows, 1),
        Vec::<u64>::new(),
        "an active transfer fills the limit"
    );
}

#[test]
fn keeping_both_names_the_copy_beside_the_original() {
    assert_eq!(
        copy_name(std::ffi::OsStr::new("notes.txt"), 7),
        std::ffi::OsString::from("notes (copy 7).txt")
    );
}

#[test]
fn local_folders_can_be_made_renamed_and_deleted() {
    let dir = std::env::temp_dir().join(format!("sftpr-rune-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let mut state = blank();
    state.set_single_tab(Tab::new(1, 0, Site::default(), dir.clone()));

    state.prompt_new_folder(Side::Local);
    state.input.replace_text("sub");
    state.submit_prompt();
    assert!(dir.join("sub").is_dir(), "the folder is made");

    state.refresh_local();
    state.select(Side::Local, 0);
    state.prompt_rename(Side::Local);
    assert_eq!(
        state.input.text, "sub",
        "the name box starts at the old name"
    );
    state.input.replace_text("renamed");
    state.submit_prompt();
    assert!(dir.join("renamed").is_dir(), "and renamed");

    state.refresh_local();
    state.select(Side::Local, 0);
    state.confirm_delete(Side::Local);
    state.submit_confirm();
    assert!(!dir.join("renamed").exists(), "and deleted");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_focused_pane_moves_with_the_arrow_keys() {
    let mut state = blank();
    demo(&mut state);
    state.select(Side::Remote, 0);
    state.step(Side::Remote, 1);
    assert_eq!(state.selected(Side::Remote), Some(1));
    state.step(Side::Remote, 5);
    assert_eq!(
        state.selected(Side::Remote),
        Some(1),
        "and stops at the last row"
    );
    assert_eq!(state.focus, Side::Remote);
}

#[test]
fn a_sheet_draws_over_the_browser() {
    let mut state = blank();
    demo(&mut state);
    // A pending host key keeps the connecting thread's reply alive until answered.
    let (reply, _answer) = oneshot::channel();
    state.sheet = Some(Sheet::HostKey {
        conn: 1,
        host: "host.example".into(),
        fingerprint: "SHA256:abc".into(),
        changed: false,
        reply: Some(reply),
    });
    let mut rt = rune::Runtime::new(
        state,
        view,
        (1280.0, 840.0),
        rune::Env {
            system_dark: true,
            scale: 1.0,
        },
    );
    rt.frame(0.0);
    assert!(rt.find("sheet").is_some(), "the modal card lays out");
    assert!(
        rt.find("sheet-accept").is_some(),
        "with its decision buttons"
    );
}

#[test]
fn the_site_list_and_a_row_render() {
    let mut state = blank();
    state.sites = vec![Site {
        name: "Test".into(),
        host: "host.example".into(),
        port: 22,
        ..Default::default()
    }];
    let mut rt = rune::Runtime::new(
        state,
        view,
        (1280.0, 840.0),
        rune::Env {
            system_dark: true,
            scale: 1.0,
        },
    );
    rt.frame(0.0);
    assert!(rt.find("sites").is_some(), "the saved-site list lays out");
    assert!(rt.find("site-0").is_some(), "and its first row with it");
}

#[test]
fn local_preview_clears_loading_and_ignores_stale_remote_text() {
    let dir = std::env::temp_dir().join(format!("sftpr-preview-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::write(dir.join("hello.txt"), "hi there").expect("write file");

    let mut state = blank();
    state.set_single_tab(Tab::new(1, 0, Site::default(), dir.clone()));
    state.refresh_local();
    state.select(Side::Local, 0);
    assert!(state.sync_preview());
    assert!(
        !state.preview.loading,
        "local preview finishes synchronously"
    );
    assert_eq!(state.preview.text, "hi there");

    // A stale remote preview with the same path or another conn must not overwrite it.
    state.apply(Event::RemoteText {
        editor_request: None,
        conn: 99,
        path: state.preview.path.clone(),
        text: "stale".into(),
        binary: false,
        truncated: false,
        result: Ok(()),
    });
    assert_eq!(state.preview.text, "hi there");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn remote_listing_respects_show_hidden_and_prunes_stale_marks() {
    let mut state = blank();
    let mut tab = Tab::new(1, 0, Site::default(), PathBuf::from("/"));
    tab.remote_dir = "/srv".into();
    tab.remote_marked.insert(".env".into());
    tab.remote_marked.insert("keep.txt".into());
    tab.remote_sel = Some(5);
    state.set_single_tab(tab);
    state.show_hidden = false;

    state.tab_by_conn_mut(1).unwrap().listing_request = Some((1, "/srv".into()));
    state.apply(Event::Listed {
        conn: 1,
        request: 1,
        path: "/srv".into(),
        result: Ok(entries(&[(".env", false, 10), ("keep.txt", false, 20)])),
    });
    let tab = state.tab().unwrap();
    assert_eq!(tab.remote_entries.len(), 1);
    assert_eq!(tab.remote_entries[0].name, "keep.txt");
    assert_eq!(tab.remote_sel, Some(0));
    assert!(!tab.remote_marked.contains(".env"));
    assert!(tab.remote_marked.contains("keep.txt"));
}

#[test]
fn op_done_updates_status_and_poll_tracks_background_work() {
    let mut state = blank();
    state.set_single_tab(Tab::new(1, 0, Site::default(), PathBuf::from("/")));
    state.tab_mut().unwrap().busy = false;
    assert!(!state.needs_poll());

    state.in_flight_ops = 1;
    assert!(state.needs_poll(), "in-flight remote op keeps poll awake");
    state.apply(Event::OpDone {
        conn: 1,
        verb: "Delete".into(),
        result: Err("permission denied".into()),
    });
    assert_eq!(state.in_flight_ops, 0);
    assert_eq!(state.status, "Delete failed: permission denied");

    state.term = Some(Term::new(2, "shell".into()));
    assert!(state.needs_poll(), "an open shell keeps poll awake");
    state.disconnect();
    assert!(state.term.is_none(), "disconnect closes the open shell");
    assert!(!state.show_term);
}

#[test]
fn cancelled_password_retry_does_not_overwrite_saved_site() {
    let mut state = blank();
    state.sites.push(Site {
        name: "demo".into(),
        host: "host.example".into(),
        password: "original".into(),
        ..Default::default()
    });
    state.set_single_tab(Tab::new(1, 0, state.sites[0].clone(), PathBuf::from("/")));
    state.sheet = Some(Sheet::Password {
        conn: 1,
        site: 0,
        host: "host.example".into(),
        user: "me".into(),
        error: String::new(),
        shell: false,
    });
    state.password.replace_text("wrong");
    state.submit_password();
    assert_eq!(
        state.sites[0].password, "original",
        "saved site password is untouched until auth succeeds"
    );
    assert!(state.pending_password.is_some());

    state.sheet = Some(Sheet::Password {
        conn: 1,
        site: 0,
        host: "host.example".into(),
        user: "me".into(),
        error: String::new(),
        shell: false,
    });
    state.dismiss_sheet();
    assert!(state.pending_password.is_none());
    assert_eq!(state.sites[0].password, "original");
}

#[test]
fn prompt_rejects_path_separators_and_keeps_sheet_open() {
    let mut state = blank();
    demo(&mut state);
    state.prompt_new_folder(Side::Local);
    state.input.replace_text("../escape");
    state.submit_prompt();
    match &state.sheet {
        Some(Sheet::Prompt { error, .. }) => assert!(!error.is_empty()),
        _ => panic!("invalid name should keep the prompt open with an error"),
    }
}

#[test]
fn simultaneous_host_key_prompts_queue_without_dropping_replies() {
    let mut state = blank();
    state.set_single_tab(Tab::new(1, 0, Site::default(), PathBuf::from("/")));
    state.term = Some(Term::new(2, "shell".into()));

    let (reply1, mut rx1) = oneshot::channel();
    let (reply2, mut rx2) = oneshot::channel();
    state.apply(Event::HostKeyPrompt {
        conn: 1,
        host: "a.example".into(),
        port: 22,
        fingerprint: "SHA256:one".into(),
        changed: false,
        reply: reply1,
    });
    state.apply(Event::HostKeyPrompt {
        conn: 2,
        host: "b.example".into(),
        port: 22,
        fingerprint: "SHA256:two".into(),
        changed: false,
        reply: reply2,
    });

    assert_eq!(
        state.sheet_queue.len(),
        1,
        "second prompt waits behind first"
    );
    assert!(rx1.try_recv().is_err(), "first waiter is still alive");
    assert!(rx2.try_recv().is_err(), "second waiter is still alive");

    state.answer_host_key(true);
    assert_eq!(rx1.try_recv().ok(), Some(true), "first prompt accepted");
    assert!(
        matches!(state.sheet, Some(Sheet::HostKey { conn: 2, .. })),
        "second prompt advances to the front"
    );

    state.answer_host_key(false);
    assert_eq!(rx2.try_recv().ok(), Some(false), "second prompt refused");
    assert!(
        state.term.is_none(),
        "refusing shell prompt closes only shell"
    );
    assert!(state.tab().is_some(), "browser stays open");
}

#[test]
fn pending_password_only_saves_for_matching_connection() {
    let mut state = blank();
    state.sites.push(Site {
        name: "demo".into(),
        host: "host.example".into(),
        password: "old".into(),
        ..Default::default()
    });
    state.pending_password = Some((7, 0, "new".into()));
    state.save_pending_password(99);
    assert_eq!(state.sites[0].password, "old", "wrong conn does not save");
    assert!(state.pending_password.is_some());
}

#[test]
fn site_editor_validates_creates_edits_and_deletes_sites() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut state = blank();

    // Validation rejects empty host and invalid port while keeping the modal open.
    state.open_site_editor(None);
    state.submit_site_editor();
    assert!(matches!(state.sheet, Some(Sheet::SiteEditor)));
    assert!(!state.site_form.error.is_empty());

    state.site_form.host.replace_text("prod.example");
    state.site_form.port.replace_text("not-a-port");
    state.submit_site_editor();
    assert!(matches!(state.sheet, Some(Sheet::SiteEditor)));
    assert!(state.site_form.error.contains("Port"));

    // Valid create saves to config and selects the new site.
    state.site_form.name.replace_text("Prod");
    state.site_form.port.replace_text("2222");
    state.site_form.user.replace_text("deploy");
    state.site_form.use_agent = false;
    state.submit_site_editor();
    assert!(state.sheet.is_none());
    assert_eq!(state.sites.len(), 1);
    assert_eq!(state.sites[0].name, "Prod");
    assert_eq!(state.sites[0].port, 2222);
    assert!(!state.sites[0].use_agent);

    // Editing preserves non-form fields like bookmarks.
    state.sites[0].bookmarks.push(config::Bookmark {
        name: "logs".into(),
        path: "/var/log".into(),
        remote: true,
    });
    state.open_site_editor(Some(0));
    state.site_form.user.replace_text("ops");
    state.submit_site_editor();
    assert_eq!(state.sites[0].user, "ops");
    assert_eq!(state.sites[0].bookmarks.len(), 1);

    // Confirming delete removes the site and persists.
    state.confirm_delete_site(0);
    assert!(matches!(state.sheet, Some(Sheet::Confirm { .. })));
    state.submit_confirm();
    assert!(state.sites.is_empty());
    assert_eq!(config::load().0.len(), 0);
}

#[test]
fn openssh_import_toggles_and_imports_only_checked_sites() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut state = blank();
    let site_a = Site {
        name: "alpha".into(),
        host: "a.example".into(),
        port: 22,
        user: "alice".into(),
        ..Default::default()
    };
    let site_b = Site {
        name: "beta".into(),
        host: "b.example".into(),
        port: 2200,
        user: "bob".into(),
        ..Default::default()
    };
    state.sheet = Some(Sheet::ImportOpenSsh {
        sites: vec![(site_a, false), (site_b, false)],
        warnings: Vec::new(),
    });
    state.toggle_import_site(1);
    state.submit_import_openssh();
    assert!(state.sheet.is_none());
    assert_eq!(state.sites.len(), 1);
    assert_eq!(state.sites[0].name, "beta");
}

#[test]
fn site_editor_and_import_sheets_render() {
    let mut state = blank();
    state.open_site_editor(None);
    let mut rt = rune::Runtime::new(
        state,
        view,
        (1280.0, 840.0),
        rune::Env {
            system_dark: true,
            scale: 1.0,
        },
    );
    rt.frame(0.0);
    assert!(
        rt.find("site-host").is_some(),
        "site editor renders host input"
    );
    assert!(
        rt.find("sheet-accept").is_some(),
        "site editor renders Save button"
    );
}

#[test]
fn path_bar_navigates_and_validates_local_folders() {
    let dir = std::env::temp_dir().join(format!("sftpr-pathbar-{}", std::process::id()));
    let sub = dir.join("nested");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&sub).expect("create sub");

    let mut state = blank();
    state.set_single_tab(Tab::new(1, 0, Site::default(), dir.clone()));
    state
        .tab_mut()
        .unwrap()
        .local_path_input
        .replace_text(sub.display().to_string());
    state.submit_path(Side::Local);
    assert_eq!(state.tab().unwrap().local_dir, sub);

    let missing = dir.join("does-not-exist");
    state
        .tab_mut()
        .unwrap()
        .local_path_input
        .replace_text(missing.display().to_string());
    state.submit_path(Side::Local);
    assert_eq!(state.tab().unwrap().local_dir, sub);
    assert!(state.status.contains("Folder not found"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn filename_filter_narrows_targets_select_all_and_navigation() {
    let mut state = blank();
    demo(&mut state);
    {
        let tab = state.tab_mut().unwrap();
        tab.remote_entries = entries(&[
            ("alpha.rs", false, 10),
            ("beta.txt", false, 20),
            ("gamma.rs", false, 30),
        ]);
        tab.remote_marked.clear();
        tab.remote_sel = Some(0);
        tab.remote_filter.replace_text(".RS");
    }
    assert_eq!(
        state.tab().unwrap().visible_indices(Side::Remote),
        vec![0, 2]
    );
    state.step(Side::Remote, 1);
    assert_eq!(
        state.selected(Side::Remote),
        Some(2),
        "step skips filtered-out rows"
    );

    state.select_all(Side::Remote);
    assert_eq!(
        state.targets(Side::Remote),
        vec!["alpha.rs".to_string(), "gamma.rs".to_string()],
        "select_all only marks visible filtered entries"
    );
}

#[test]
fn pane_shortcuts_handle_tab_preview_shift_mark_and_input_focus() {
    let mut state = blank();
    demo(&mut state);
    state.focus = Side::Remote;
    let mut rt = rune::Runtime::new(
        state,
        view,
        (1280.0, 840.0),
        rune::Env {
            system_dark: true,
            scale: 1.0,
        },
    );
    rt.frame(0.0);
    assert!(rt.find("Local-path").is_some(), "local path bar renders");
    assert!(rt.find("Remote-filter").is_some(), "remote filter renders");
    assert!(rt.find("view-preview").is_some(), "preview toggle renders");

    let mut state = blank();
    demo(&mut state);
    state.focus = Side::Remote;
    state.tab_mut().unwrap().remote_entries =
        entries(&[("a", false, 1), ("b", false, 2), ("c", false, 3)]);
    state.tab_mut().unwrap().remote_marked.clear();
    state.select(Side::Remote, 0);

    let mut tx = Tx::default();
    assert!(keys(&mut state, &KeyEvent::from(Key::Tab), &mut tx));
    assert_eq!(state.focus, Side::Local);

    assert!(keys(
        &mut state,
        &KeyEvent::from(Key::Command('p')),
        &mut tx
    ));
    assert!(!state.show_preview);

    state.focus = Side::Remote;
    let mut shift_down = KeyEvent::from(Key::Down);
    shift_down.mods.shift = true;
    assert!(keys(&mut state, &shift_down, &mut tx));
    assert_eq!(
        state.targets(Side::Remote),
        vec!["a".to_string(), "b".to_string()]
    );

    // When a filter input is focused, Backspace is not swallowed by pane navigation,
    // and Escape blurs the input instead of disconnecting.
    state.tab_mut().unwrap().remote_filter.focused = true;
    assert!(!keys(&mut state, &KeyEvent::from(Key::Backspace), &mut tx));
    assert!(keys(&mut state, &KeyEvent::from(Key::Escape), &mut tx));
    assert!(!state.tab().unwrap().remote_filter.focused);
    assert!(
        state.tab().is_some(),
        "Escape blurred input without disconnecting"
    );
}

#[test]
fn settings_and_history_modals_persist_and_render() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut state = blank();

    state.open_settings();
    state.prefs.max_concurrent = 1;
    state.adjust_max_concurrent(-5);
    assert_eq!(state.prefs.max_concurrent, 1, "clamped at 1");
    state.adjust_max_concurrent(20);
    assert_eq!(state.prefs.max_concurrent, 8, "clamped at 8");
    assert_eq!(config::load().1.max_concurrent, 8, "persisted to config");

    let mut rt = rune::Runtime::new(
        state,
        view,
        (1280.0, 840.0),
        rune::Env {
            system_dark: true,
            scale: 1.0,
        },
    );
    rt.frame(0.0);
    assert!(rt.find("pref-conc-up").is_some());
    assert!(rt.find("pref-overwrite").is_some());

    // History modal loads and clears entries.
    history::log_many(&[history::HistoryEntry {
        timestamp: "2026-12-04T09:00:00Z".into(),
        epoch: 1.0,
        source_path: "/local/report.pdf".into(),
        destination_path: "/srv/report.pdf".into(),
        direction: "upload".into(),
        hostname: "host.example".into(),
        username: "me".into(),
        file_size: 2048,
        status: "complete".into(),
        error_message: None,
        duration: Some(0.5),
    }]);
    let mut state = blank();
    state.open_history();
    match &state.sheet {
        Some(Sheet::History { entries }) => assert_eq!(entries.len(), 1),
        _ => panic!("expected History sheet"),
    }
    state.clear_history();
    assert!(history::load().is_empty());
}

#[test]
fn editor_warns_on_unsaved_changes_and_saves_local_file() {
    let dir = std::env::temp_dir().join(format!("sftpr-edit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file = dir.join("note.txt");
    std::fs::write(&file, "before").expect("write");

    let mut state = blank();
    state.set_single_tab(Tab::new(1, 0, Site::default(), dir.clone()));
    state.refresh_local();
    state.select(Side::Local, 0);
    state.open_editor(Side::Local);
    assert!(matches!(state.sheet, Some(Sheet::Editor)));
    assert_eq!(state.editor.text.text, "before");
    assert!(!state.editor.is_dirty());

    state.editor.text.replace_text("after");
    assert!(state.editor.is_dirty());
    // First close warns instead of discarding unsaved edits.
    state.close_editor(false);
    assert!(matches!(state.sheet, Some(Sheet::Editor)));
    assert!(state.editor.confirm_discard);

    state.save_editor();
    assert!(state.sheet.is_none());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "after");

    // A file removed after listing must not be recreated by an empty editor.
    std::fs::remove_file(&file).unwrap();
    state.open_editor(Side::Local);
    assert!(matches!(state.sheet, Some(Sheet::Editor)));
    assert!(!state.editor.can_save());
    state.save_editor();
    assert!(!file.exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bookmarks_add_jump_remove_and_f1_opens_shortcuts() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let dir = std::env::temp_dir().join(format!("sftpr-bm-{}", std::process::id()));
    let sub = dir.join("work");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&sub).expect("sub dir");

    let mut state = blank();
    let site = Site {
        name: "demo".into(),
        host: "host.example".into(),
        port: 22,
        ..Default::default()
    };
    state.sites.push(site.clone());
    state.set_single_tab(Tab::new(1, 0, site, sub.clone()));

    state.open_bookmarks();
    state.add_bookmark(Side::Local);
    assert_eq!(state.tab().unwrap().site.bookmarks.len(), 1);
    assert_eq!(config::load().0[0].bookmarks.len(), 1);

    // Navigate away, then jump back via the bookmark.
    state.navigate_local(dir.clone());
    assert_eq!(state.tab().unwrap().local_dir, dir);
    state.goto_bookmark(0);
    assert_eq!(state.tab().unwrap().local_dir, sub);

    state.remove_bookmark(0);
    assert!(state.tab().unwrap().site.bookmarks.is_empty());

    // F1 opens the keyboard shortcuts sheet.
    let mut tx = Tx::default();
    assert!(keys(&mut state, &KeyEvent::from(Key::Function(1)), &mut tx));
    assert!(matches!(state.sheet, Some(Sheet::Shortcuts)));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn interactive_compare_filters_by_checked_rows_and_renders() {
    let mut state = blank();
    compare_scene(&mut state);
    // Uncheck the first row and verify selected sets reflect the toggle.
    let before_count = match &state.sheet {
        Some(Sheet::Compare { comparison }) => comparison.rows.len(),
        _ => panic!("expected Compare sheet"),
    };
    assert!(before_count >= 3);
    state.set_all_compare_rows(false);
    if let Some(Sheet::Compare { comparison }) = &state.sheet {
        assert!(comparison.selected_to_local().is_empty());
        assert!(comparison.selected_to_remote().is_empty());
    }
    state.toggle_compare_row(0);
    let mut rt = rune::Runtime::new(
        state,
        view,
        (1280.0, 840.0),
        rune::Env {
            system_dark: true,
            scale: 1.0,
        },
    );
    rt.frame(0.0);
    assert!(
        rt.find("compare-list").is_some(),
        "compare checklist renders"
    );
    assert!(rt.find("compare-row-0").is_some(), "compare row renders");
}

#[test]
fn modified_label_formats_timestamps_and_history_exports() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    assert!(modified_label(None).is_empty());
    assert_eq!(
        modified_label(Some(std::time::UNIX_EPOCH)).len(),
        16,
        "YYYY-MM-DD HH:MM is 16 chars"
    );

    history::log_many(&[history::HistoryEntry {
        timestamp: "2026-12-04T09:30:00Z".into(),
        epoch: 2.0,
        source_path: "/srv/a.txt".into(),
        destination_path: "/local/a.txt".into(),
        direction: "download".into(),
        hostname: "host.example".into(),
        username: "me".into(),
        file_size: 128,
        status: "complete".into(),
        error_message: None,
        duration: Some(0.1),
    }]);
    let mut state = blank();
    state.export_history("csv");
    assert!(state.status.contains("Exported 1 entries"));
    assert!(config::home_dir().join("sftpr-history.csv").is_file());
}

#[test]
fn multiple_tabs_switch_update_in_background_and_close_with_ctrl_w() {
    let mut state = blank();
    let site_a = Site {
        name: "Alpha".into(),
        host: "a.example".into(),
        port: 22,
        ..Default::default()
    };
    let site_b = Site {
        name: "Beta".into(),
        host: "b.example".into(),
        port: 22,
        ..Default::default()
    };
    let mut tab_a = Tab::new(1, 0, site_a, PathBuf::from("/"));
    tab_a.remote_dir = "/a".into();
    let mut tab_b = Tab::new(2, 1, site_b, PathBuf::from("/"));
    tab_b.remote_dir = "/b".into();
    state.tabs = vec![tab_a, tab_b];
    state.active_tab = Some(1);

    // Background tab (conn 1) still receives Event::Listed while tab 1 (conn 2) is active.
    state.tab_by_conn_mut(1).unwrap().listing_request = Some((1, "/a".into()));
    state.apply(Event::Listed {
        conn: 1,
        request: 1,
        path: "/a".into(),
        result: Ok(entries(&[("bg.txt", false, 42)])),
    });
    assert_eq!(state.tabs[0].remote_entries.len(), 1);
    assert_eq!(state.tabs[0].remote_entries[0].name, "bg.txt");

    // Tab bar renders Saved sites + both open tabs.
    let mut rt = rune::Runtime::new(
        state,
        view,
        (1280.0, 840.0),
        rune::Env {
            system_dark: true,
            scale: 1.0,
        },
    );
    rt.frame(0.0);
    assert!(rt.find("tab-bar").is_some());
    assert!(rt.find("tab-sites").is_some());
    assert!(rt.find("tab-0").is_some());
    assert!(rt.find("tab-1").is_some());

    // Switching to Saved sites and closing via Ctrl+W works cleanly.
    let mut state = blank();
    state.tabs = vec![
        Tab::new(1, 0, Site::default(), PathBuf::from("/")),
        Tab::new(2, 1, Site::default(), PathBuf::from("/")),
    ];
    state.active_tab = Some(1);
    let mut tx = Tx::default();
    assert!(keys(
        &mut state,
        &KeyEvent::from(Key::Command('w')),
        &mut tx
    ));
    assert_eq!(state.tabs.len(), 1);
    assert_eq!(state.active_tab, Some(0));
    state.select_tab(None);
    assert!(state.tab().is_none());
    assert_eq!(
        state.tabs.len(),
        1,
        "switching to Saved sites keeps open tabs"
    );
}

#[test]
fn restore_sheet_renders_and_dismiss_clears_saved_sessions() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let saved = SavedSession {
        site_name: "prod".into(),
        title: "Prod".into(),
        remote_dir: "/srv/app".into(),
        local_dir: "/tmp".into(),
    };
    session::save_sessions(std::slice::from_ref(&saved)).unwrap();

    let mut state = blank();
    state.sheet = Some(Sheet::Restore {
        items: vec![(saved, true)],
    });
    state.toggle_restore_item(0);
    if let Some(Sheet::Restore { items }) = &state.sheet {
        assert!(!items[0].1);
    }
    let mut rt = rune::Runtime::new(
        state,
        view,
        (1280.0, 840.0),
        rune::Env {
            system_dark: true,
            scale: 1.0,
        },
    );
    rt.frame(0.0);
    assert!(rt.find("restore-list").is_some());
    assert!(rt.find("restore-row-0").is_some());

    let mut state = blank();
    state.sheet = Some(Sheet::Restore { items: Vec::new() });
    state.dismiss_sheet();
    assert!(session::load_sessions().is_empty());
}

fn pump_until(state: &mut State, mut done: impl FnMut(&State) -> bool) -> bool {
    for _ in 0..200 {
        state.pump();
        if done(state) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    state.pump();
    done(state)
}

#[test]
fn end_to_end_connect_list_transfer_edit_and_remote_ops() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let local_dir = std::env::temp_dir().join(format!("sftpr-rune-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&local_dir);
    std::fs::create_dir_all(&local_dir).expect("local dir");
    std::fs::write(local_dir.join("upload.txt"), b"from local").expect("local file");

    let mut state = blank();
    let server = state.rt.block_on(crate::test_support::start());
    std::fs::write(server.root.join("hello.txt"), b"from remote").expect("remote file");

    let mut site = server.site.clone();
    site.local_dir = local_dir.display().to_string();
    state.sites.push(site);
    state.connect(0);

    assert!(
        pump_until(&mut state, |s| {
            s.tab().is_some_and(|t| {
                t.remote.is_some()
                    && !t.busy
                    && t.remote_entries.iter().any(|e| e.name == "hello.txt")
            })
        }),
        "connected and listed remote hello.txt"
    );

    // Download remote file.
    state.download_names(&["hello.txt".into()]);
    assert!(
        pump_until(&mut state, |s| {
            s.queue.len() == 1 && s.queue[0].status == Status::Done
        }),
        "download completed"
    );
    assert_eq!(
        std::fs::read(local_dir.join("hello.txt")).unwrap(),
        b"from remote"
    );

    // Upload local file.
    state.upload_names(&["upload.txt".into()]);
    assert!(
        pump_until(&mut state, |s| {
            s.queue.len() == 2 && s.queue[1].status == Status::Done
        }),
        "upload completed"
    );
    assert_eq!(
        std::fs::read(server.root.join("upload.txt")).unwrap(),
        b"from local"
    );

    // Remote mkdir -> OpDone reloads listing.
    state.create_folder(Side::Remote, "docs");
    assert!(
        pump_until(&mut state, |s| {
            s.in_flight_ops == 0
                && s.tab()
                    .is_some_and(|t| !t.busy && t.remote_entries.iter().any(|e| e.name == "docs"))
        }),
        "remote mkdir reloaded listing"
    );
    assert!(server.root.join("docs").is_dir());

    // Remote View/Edit -> Op::Write updates file on server.
    let hello_idx = state
        .tab()
        .unwrap()
        .remote_entries
        .iter()
        .position(|e| e.name == "hello.txt")
        .unwrap();
    state.select(Side::Remote, hello_idx);
    state.open_editor(Side::Remote);
    assert!(
        pump_until(&mut state, |s| !s.editor.loading),
        "remote editor loaded"
    );
    assert_eq!(state.editor.text.text, "from remote");
    state.editor.text.replace_text("edited via rune");
    state.save_editor();
    assert!(
        pump_until(&mut state, |s| s.in_flight_ops == 0),
        "remote save completed"
    );
    assert_eq!(
        std::fs::read_to_string(server.root.join("hello.txt")).unwrap(),
        "edited via rune"
    );

    // Remote delete -> OpDone reloads listing.
    state.delete_entries(Side::Remote, &["docs".into()]);
    assert!(
        pump_until(&mut state, |s| {
            s.in_flight_ops == 0
                && s.tab()
                    .is_some_and(|t| !t.busy && !t.remote_entries.iter().any(|e| e.name == "docs"))
        }),
        "remote delete reloaded listing"
    );
    assert!(!server.root.join("docs").exists());

    let _ = std::fs::remove_dir_all(&local_dir);
}

#[test]
fn end_to_end_batch_conflict_and_conflict_cancel() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let local_dir =
        std::env::temp_dir().join(format!("sftpr-rune-conflict-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&local_dir);
    std::fs::create_dir_all(&local_dir).expect("local dir");
    std::fs::write(local_dir.join("a.txt"), b"old a").unwrap();
    std::fs::write(local_dir.join("b.txt"), b"old b").unwrap();
    std::fs::write(local_dir.join("c.txt"), b"old c").unwrap();

    let mut state = blank();
    state.prefs.max_concurrent = 1;
    let server = state.rt.block_on(crate::test_support::start());
    std::fs::write(server.root.join("a.txt"), b"new a").unwrap();
    std::fs::write(server.root.join("b.txt"), b"new b").unwrap();
    std::fs::write(server.root.join("c.txt"), b"new c").unwrap();
    std::fs::write(server.root.join("d.txt"), b"new d").unwrap();

    let mut site = server.site.clone();
    site.local_dir = local_dir.display().to_string();
    state.sites.push(site);
    state.connect(0);
    assert!(pump_until(&mut state, |s| {
        s.tab().is_some_and(|t| t.remote.is_some() && !t.busy)
    }));

    // Batch download of a.txt and b.txt: resolving the first with Replace all resolves both.
    state.download_names(&["a.txt".into(), "b.txt".into()]);
    assert!(
        pump_until(&mut state, |s| matches!(
            s.sheet,
            Some(Sheet::Conflict { .. })
        )),
        "first conflict opened"
    );
    let first_id = match state.sheet {
        Some(Sheet::Conflict { id }) => id,
        _ => unreachable!(),
    };
    state.resolve_batch(first_id, Choice::Replace);
    assert!(
        pump_until(&mut state, |s| {
            s.queue.len() == 2 && s.queue.iter().all(|t| t.status == Status::Done)
        }),
        "batch replace completed both files without a second prompt"
    );
    assert!(state.sheet.is_none());
    assert_eq!(std::fs::read(local_dir.join("a.txt")).unwrap(), b"new a");
    assert_eq!(std::fs::read(local_dir.join("b.txt")).unwrap(), b"new b");

    // Cancelling a transfer while in Status::Conflict marks it Skipped and closes its sheet.
    state.download_names(&["c.txt".into(), "d.txt".into()]);
    assert!(
        pump_until(&mut state, |s| matches!(
            s.sheet,
            Some(Sheet::Conflict { .. })
        )),
        "conflict sheet opened for c.txt"
    );
    let c_id = match state.sheet {
        Some(Sheet::Conflict { id }) => id,
        _ => unreachable!(),
    };
    assert!(
        pump_until(&mut state, |s| {
            s.queue
                .iter()
                .any(|row| row.job.display_name() == "d.txt" && row.status == Status::Done)
        }),
        "an unrelated file completes while the conflict still awaits a decision"
    );
    assert!(matches!(state.sheet, Some(Sheet::Conflict { id }) if id == c_id));
    state.cancel(c_id);
    assert!(state.sheet.is_none(), "conflict sheet closed on cancel");
    let c_xfer = state.queue.iter().find(|t| t.id == c_id).unwrap();
    assert_eq!(c_xfer.status, Status::Skipped);
    assert!(c_xfer.conflict.is_none());
    assert_eq!(std::fs::read(local_dir.join("c.txt")).unwrap(), b"old c");

    let _ = std::fs::remove_dir_all(&local_dir);
}

#[test]
fn transient_failures_auto_retry_twice_and_manual_retry_resets() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut state = blank();
    state.paused = true; // Keep re-queued transfers in Status::Queued so we can inspect them.

    let server = state.rt.block_on(crate::test_support::start());
    state.sites.push(server.site.clone());
    state.connect(0);
    assert!(pump_until(&mut state, |s| {
        s.tab().is_some_and(|t| t.remote.is_some())
    }));
    let remote = state.tab().unwrap().remote.clone().unwrap();

    let make_job = |name: &str| Job {
        conn: 1,
        direction: Direction::Download,
        remote_path: format!("/{name}"),
        local_path: PathBuf::from(format!("/tmp/{name}")),
        size: 10,
        overwrite: true,
        site_name: "test".into(),
        host: "127.0.0.1".into(),
        user: "tester".into(),
        batch_id: 1,
        batch_label: "test".into(),
        resume_id: None,
        remote: remote.clone(),
    };

    // Transient failure retries twice, then fails on the 3rd attempt.
    let mut t = Transfer::new(10, make_job("flaky.bin"));
    t.status = Status::Active;
    state.queue.push(t);

    state.finish(10, Err(TransferFailure::Retryable("reset 1".into())));
    assert_eq!(state.queue[0].status, Status::Queued);
    assert_eq!(state.queue[0].retries, 1);

    state.queue[0].status = Status::Active;
    state.finish(10, Err(TransferFailure::Retryable("reset 2".into())));
    assert_eq!(state.queue[0].status, Status::Queued);
    assert_eq!(state.queue[0].retries, 2);

    state.queue[0].status = Status::Active;
    state.finish(10, Err(TransferFailure::Retryable("reset 3".into())));
    assert_eq!(state.queue[0].status, Status::Failed);

    // Manual Retry resets status and retry counter.
    state.retry(10);
    assert_eq!(state.queue[0].status, Status::Queued);
    assert_eq!(state.queue[0].retries, 0);

    // Permanent failure does not auto-retry.
    let mut p = Transfer::new(11, make_job("denied.bin"));
    p.status = Status::Active;
    state.queue.push(p);
    state.finish(
        11,
        Err(TransferFailure::Permanent("permission denied".into())),
    );
    assert_eq!(state.queue[1].status, Status::Failed);
    assert_eq!(state.queue[1].retries, 0);
}

/// A transfer that fails mid-way leaves nothing at its destination: the upload's staged
/// sibling is removed from the remote folder, and the download is never published.
#[test]
fn failed_transfers_remove_partial_destinations() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let local_dir = std::env::temp_dir().join(format!("sftpr-rune-partial-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&local_dir);
    std::fs::create_dir_all(&local_dir).expect("local dir");
    std::fs::write(local_dir.join("ok.txt"), b"ok").unwrap();
    std::fs::write(local_dir.join("failwrite.txt"), b"payload").unwrap();

    let mut state = blank();
    let server = state.rt.block_on(crate::test_support::start());
    let fail_dir = server.root.join("failwrite");
    std::fs::create_dir(&fail_dir).unwrap();
    std::fs::write(server.root.join("failread.bin"), b"remote").unwrap();

    let mut site = server.site.clone();
    site.local_dir = local_dir.display().to_string();
    state.sites.push(site);
    state.connect(0);
    assert!(pump_until(&mut state, |s| {
        s.tab().is_some_and(|t| t.remote.is_some() && !t.busy)
    }));

    // The test server fails every write to "failwrite" and every read of "failread".
    state.upload_names(&["ok.txt".into()]);
    state.navigate_remote("/failwrite".into());
    assert!(pump_until(&mut state, |s| s.remote_folder_ready()));
    state.upload_names(&["failwrite.txt".into()]);
    state.navigate_remote("/".into());
    assert!(pump_until(&mut state, |s| s.remote_folder_ready()));
    state.download_names(&["failread.bin".into()]);

    assert!(
        pump_until(&mut state, |s| {
            s.queue.len() == 3 && s.queue.iter().all(|t| t.status.finished())
        }),
        "all three transfers settled: {:?}",
        state.queue.iter().map(|t| t.status).collect::<Vec<_>>()
    );
    let statuses: Vec<Status> = state.queue.iter().map(|t| t.status).collect();
    assert_eq!(statuses.iter().filter(|s| **s == Status::Done).count(), 1);
    assert_eq!(statuses.iter().filter(|s| **s == Status::Failed).count(), 2);
    assert_eq!(std::fs::read(server.root.join("ok.txt")).unwrap(), b"ok");
    assert!(
        std::fs::read_dir(&fail_dir).unwrap().next().is_none(),
        "partial upload left behind: {statuses:?}"
    );
    assert!(
        !local_dir.join("failread.bin").exists(),
        "partial download left behind: {statuses:?}"
    );

    let _ = std::fs::remove_dir_all(&local_dir);
}

/// A download interrupted by quitting is saved with its checkpoint, and a new run resumes it
/// from the confirmed prefix as soon as its site connects.
#[test]
fn restores_a_checkpointed_download_on_app_restart() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut state = blank();
    let server = state.rt.block_on(crate::test_support::start());
    let local_dir = server.root.join("local");
    std::fs::create_dir_all(&local_dir).unwrap();

    let mut site = server.site.clone();
    site.local_dir = local_dir.display().to_string();
    state.sites.push(site.clone());
    state.connect(0);
    assert!(pump_until(&mut state, |s| {
        s.tab().is_some_and(|t| t.remote.is_some())
    }));

    // The download had written its first 5 bytes when the earlier run ended.
    let destination = local_dir.join("interrupted.bin");
    let payload = b"first and remaining data";
    std::fs::write(server.root.join("interrupted.bin"), payload).unwrap();
    let token = remote::new_resume_id().unwrap();
    let job = Job {
        conn: 1,
        direction: Direction::Download,
        remote_path: "/interrupted.bin".into(),
        local_path: destination.clone(),
        size: payload.len() as u64,
        overwrite: false,
        site_name: site.name.clone(),
        host: site.host.clone(),
        user: site.user.clone(),
        batch_id: 1,
        batch_label: "test".into(),
        resume_id: Some(token),
        remote: state.tab().unwrap().remote.clone().unwrap(),
    };
    let stage = state
        .rt
        .block_on(remote::stage_download_for_test(&job, &payload[..5]));
    let mut transfer = Transfer::new(99, job);
    transfer.status = Status::Active;
    transfer.done = 5;
    state.queue.push(transfer);
    state.persist_queue();

    let queued = session::load_queue();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].direction, "download");
    assert_eq!(queued[0].remote_path, "/interrupted.bin");
    assert_eq!(queued[0].resume_id, Some(token));
    assert!(!destination.exists());
    drop(state);

    let mut restarted = blank();
    restarted.pending = session::load_queue();
    restarted.sites.push(site);
    restarted.connect(0);
    assert!(
        pump_until(&mut restarted, |s| {
            s.queue.len() == 1 && s.queue[0].status == Status::Done
        }),
        "the saved download finished from its checkpoint"
    );
    assert_eq!(std::fs::read(&destination).unwrap(), payload);
    assert_eq!(restarted.queue[0].job.resume_id, Some(token));
    assert!(!stage.exists(), "the staged partial file is gone");
}

#[test]
fn remote_navigation_commits_only_the_latest_successful_listing() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut state = blank();
    demo(&mut state);
    let tab = state.tab_mut().unwrap();
    let original_dir = tab.remote_dir.clone();
    let original_name = tab.remote_entries[0].name.clone();
    let conn = tab.conn;
    tab.busy = true;
    tab.listing_request = Some((2, "/missing".into()));

    state.apply(Event::Listed {
        conn,
        request: 1,
        path: "/superseded".into(),
        result: Ok(entries(&[("wrong.txt", false, 1)])),
    });
    assert!(state.tab().unwrap().busy);
    assert_eq!(state.tab().unwrap().remote_dir, original_dir);
    assert_eq!(state.tab().unwrap().remote_entries[0].name, original_name);

    state.apply(Event::Listed {
        conn,
        request: 2,
        path: "/missing".into(),
        result: Err("not found".into()),
    });
    assert!(!state.tab().unwrap().busy);
    assert_eq!(state.tab().unwrap().remote_dir, original_dir);
    assert_eq!(state.tab().unwrap().remote_entries[0].name, original_name);

    state.tab_mut().unwrap().listing_request = Some((3, "/next".into()));
    state.apply(Event::Listed {
        conn,
        request: 3,
        path: "/next".into(),
        result: Ok(entries(&[("next.txt", false, 1)])),
    });
    let tab = state.tab().unwrap();
    assert_eq!(tab.remote_dir, "/next");
    assert_eq!(tab.remote_path_input.text, "/next");
    assert_eq!(tab.remote_entries[0].name, "next.txt");
}

#[test]
fn selection_survives_reordering_and_filtered_rows_cannot_be_renamed() {
    let mut state = blank();
    demo(&mut state);
    let tab = state.tab_mut().unwrap();
    tab.remote_entries = entries(&[("alpha.txt", false, 1), ("beta.txt", false, 2)]);
    let conn = tab.conn;
    let path = tab.remote_dir.clone();
    state.select(Side::Remote, 0);
    state.flip_sort();
    assert_eq!(
        state.selected_name(Side::Remote).as_deref(),
        Some("alpha.txt")
    );

    state.tab_mut().unwrap().listing_request = Some((1, path.clone()));
    state.apply(Event::Listed {
        conn,
        request: 1,
        path,
        result: Ok(entries(&[
            ("alpha.txt", false, 1),
            ("beta.txt", false, 2),
            ("gamma.txt", false, 3),
        ])),
    });
    assert_eq!(
        state.selected_name(Side::Remote).as_deref(),
        Some("alpha.txt")
    );

    state.tab_mut().unwrap().remote_filter.replace_text("beta");
    assert_eq!(state.selected(Side::Remote), None);
    state.prompt_rename(Side::Remote);
    assert!(state.sheet.is_none());
    state.step(Side::Remote, 1);
    assert_eq!(
        state.selected_name(Side::Remote).as_deref(),
        Some("beta.txt")
    );
}

#[test]
fn local_rename_refuses_an_existing_destination() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let dir = config::home_dir().join("rename");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("draft.txt"), "draft").unwrap();
    std::fs::write(dir.join("final.txt"), "final").unwrap();
    let mut state = blank();
    state.set_single_tab(Tab::new(1, 0, Site::default(), dir.clone()));
    state.refresh_local();
    state.prompt_rename(Side::Local);
    state.input.replace_text("final.txt");
    state.submit_prompt();

    assert_eq!(
        std::fs::read_to_string(dir.join("draft.txt")).unwrap(),
        "draft"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("final.txt")).unwrap(),
        "final"
    );
}

#[test]
fn remote_editor_retains_draft_after_save_failure_and_blocks_save_after_read_failure() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut state = blank();
    let server = state.rt.block_on(crate::test_support::start());
    std::fs::create_dir(server.root.join("failwrite")).unwrap();
    let original = server.root.join("failwrite/original.txt");
    std::fs::write(&original, "original").unwrap();
    let unreadable = server.root.join("failwrite/failread.txt");
    std::fs::write(&unreadable, "keep").unwrap();
    let mut site = server.site.clone();
    site.remote_dir = "/failwrite".into();
    state.sites.push(site);
    state.connect(0);
    assert!(pump_until(&mut state, |s| s.remote_folder_ready()));

    state.select(Side::Remote, 0);
    state.open_editor(Side::Remote);
    assert!(pump_until(&mut state, |s| !s.editor.loading));
    assert!(!state.editor.error.is_empty());
    assert!(!state.editor.can_save());
    state.save_editor();
    assert_eq!(state.in_flight_ops, 0);
    assert_eq!(std::fs::read_to_string(&unreadable).unwrap(), "keep");

    state.close_editor(false);
    state.select(Side::Remote, 1);
    state.open_editor(Side::Remote);
    assert!(pump_until(&mut state, |s| !s.editor.loading));
    assert!(state.editor.can_save());
    state.editor.text.replace_text("draft");
    state.save_editor();
    assert!(state.editor.saving);
    state.close_editor(false);
    assert!(matches!(state.sheet, Some(Sheet::Editor)));
    assert!(pump_until(&mut state, |s| !s.editor.saving));
    assert!(matches!(state.sheet, Some(Sheet::Editor)));
    assert!(state.editor.is_dirty());
    assert!(state.editor.can_save());
    assert_eq!(state.editor.text.text, "draft");
    assert!(state.editor.error.contains("Save failed"));
    assert_eq!(std::fs::read_to_string(&original).unwrap(), "original");
}

#[test]
fn queued_jobs_reconnect_and_completed_rows_do_not_block_quit() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut state = blank();
    let server = state.rt.block_on(crate::test_support::start());
    let local_dir = config::home_dir().join("downloads");
    std::fs::create_dir_all(&local_dir).unwrap();
    std::fs::write(server.root.join("file.txt"), "payload").unwrap();

    let mut site = server.site.clone();
    site.local_dir = local_dir.display().to_string();
    state.sites.push(site);
    state.connect(0);
    assert!(pump_until(&mut state, |s| s.remote_folder_ready()));

    state.toggle_pause();
    state.download_names(&["file.txt".into()]);
    assert!(pump_until(&mut state, |s| s.queue.len() == 1));
    assert!(state.request_quit(), "a paused job is still unfinished");
    state.confirm_quit = false;
    let old_conn = state.queue[0].job.conn;
    state.close_tab(0);
    state.toggle_pause();
    assert_eq!(state.queue[0].status, Status::Queued);

    state.connect(0);
    assert!(pump_until(&mut state, |s| s.queue[0].status == Status::Done));
    assert_ne!(state.queue[0].job.conn, old_conn);
    assert_eq!(
        std::fs::read_to_string(local_dir.join("file.txt")).unwrap(),
        "payload"
    );
    assert!(session::load_queue().is_empty());
    assert!(
        !state.request_quit(),
        "completed rows and open tabs do not block quit"
    );
}

#[test]
fn cancel_all_stops_discovery_and_never_dispatches_queued_rows() {
    let _guard = crate::test_support::lock();
    let _env = crate::test_support::TempEnv::new();
    let mut state = blank();
    let server = state.rt.block_on(crate::test_support::start());
    let local_dir = config::home_dir().join("downloads");
    std::fs::create_dir_all(&local_dir).unwrap();
    std::fs::write(server.root.join("a.txt"), "a").unwrap();
    std::fs::write(server.root.join("b.txt"), "b").unwrap();

    let mut site = server.site.clone();
    site.local_dir = local_dir.display().to_string();
    state.sites.push(site);
    state.connect(0);
    assert!(pump_until(&mut state, |s| s.remote_folder_ready()));
    let walk = Arc::new(AtomicBool::new(false));
    state.walks.push(walk.clone());
    assert!(
        state.request_quit(),
        "discovery counts even before it queues a file"
    );
    state.confirm_quit = false;

    state.toggle_pause();
    state.download_names(&["a.txt".into(), "b.txt".into()]);
    assert!(pump_until(&mut state, |s| s.queue.len() == 2));
    let late_job = state.queue[0].job.clone();
    // Leave dispatch enabled to catch any accidental call to drive from Cancel all.
    state.paused = false;
    state.cancel_all();
    state.apply(Event::Enqueue {
        jobs: vec![late_job],
        cancelled: walk.clone(),
    });

    assert!(walk.load(Ordering::Relaxed));
    assert_eq!(state.queue.len(), 2);
    assert!(state
        .queue
        .iter()
        .all(|row| row.status == Status::Skipped && row.started.is_none()));
    assert!(session::load_queue().is_empty());
    assert!(!state.request_quit());
}

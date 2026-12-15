//! `impl Diffui`: construction, [`Diffui::perform`], the repository event
//! router, and the orchestration helpers they share. The types and free
//! functions it uses stay at the crate root, reached via `super::*`.

use super::*;
use crate::Cx;
use crate::keys as keyboard;
use diffui_core::SyntaxSpan;
// `super::*` is a glob, which loses to the prelude for the `column!` macro name
// — import it directly so `column![…]` in `view` resolves. The other widget
// builders (`row!`/`stack!`/`container`) aren't shadowed and come via the glob.
use crate::prose::Prose;

impl Diffui {
    pub(crate) fn new(cli: Cli, saved: WindowState, cx: &mut Cx) -> Self {
        let (config, user_config, config_files) = AppConfig::load();
        crate::typography::set_ui_font(config.ui_font);
        // A keymap or command problem is never fatal: a config written against
        // another build still opens the app, having said once what it had to
        // skip.
        let plugins = crate::plugins::Plugins::scan(&config_files.plugins);
        let (registry, keymap, problems) = Self::derive_commands(&user_config, &plugins);
        let sidebar_min_width = sidebar::min_width(config);
        // Restore the persisted sidebar split and window geometry. The window
        // size/position seed the in-memory tracking; the compositor's `Opened`
        // event overwrites them with the real values a frame later, but seeding
        // keeps them correct in between. The sidebar is clamped to that size, so
        // a stale width — from a narrower font config, or from the wider display
        // the file was written on — can't reopen with an unusable split.
        let window_size = saved
            .size()
            .map(|(w, h)| Size::new(w, h))
            .unwrap_or(DEFAULT_WINDOW_SIZE);
        let requested_sidebar_width = saved
            .sidebar_width
            .filter(|w| w.is_finite() && *w > 0.0)
            .unwrap_or(sidebar::DEFAULT_WIDTH);
        let requested_file_nav_width = saved
            .file_nav_width
            .filter(|w| w.is_finite() && *w > 0.0)
            .unwrap_or(diff_panel::DEFAULT_FILE_NAV_WIDTH);
        let sidebar_width = resize_handle::clamp_width_with_reserve(
            requested_sidebar_width,
            sidebar_min_width,
            window_size.width,
            requested_file_nav_width + 2.0 + resize_handle::MIN_DIFF_PANE_WIDTH,
        );
        let file_nav_width = resize_handle::clamp_width(
            requested_file_nav_width,
            diff_panel::MIN_FILE_NAV_WIDTH,
            (window_size.width - sidebar_width - 2.0).max(diff_panel::MIN_FILE_NAV_WIDTH),
        );
        let window_position = saved.position().map(|(x, y)| Point::new(x, y));
        let window_display = saved.display.clone();

        // Launch precedence: paths named on the command line (`diffui .`,
        // `--path`) win; else restore the last session, plus the current
        // directory when it is inside a repository (the `cd repo && diffui`
        // terminal flow), which is added if the session lacks it and
        // focused either way. A named path is a GitHub PR reference (URL /
        // `owner/repo#123`) or a repository path; session and cwd entries are
        // always local repos (PR tabs are session-only and never persisted).
        // Only named-path failures surface an error — the user named those
        // this launch. A vanished session repo or a non-repo cwd (e.g. `/`
        // from the Finder/Dock launcher) is silently skipped, leaving the
        // session or the welcome screen rather than a "not inside a
        // repository" error.
        enum BootTarget {
            Repo(Repository),
            /// A repository on another machine, from the session: its root
            /// as saved, opened without asking the host first.
            Remote(diffui_core::remote::RemoteTarget),
            Pr(diffui_core::forge::ForgePr),
            Diff(diffui_core::patch::DiffInput),
        }
        // `host:/path` is a repository on a host unless it is, improbably, a
        // path here.
        let remote_target = |text: &str| {
            diffui_core::remote::RemoteTarget::parse(text).filter(|_| !Path::new(text).exists())
        };
        // Named on the command line: opened once the app is up, since where
        // its root is has to be asked of the host.
        let mut remote_opens = Vec::new();
        // A link can name a plugin's forge: its manifest says how its links
        // read, before any script runs.
        let boot_forges = plugins.forge_kinds();
        let mut targets: Vec<BootTarget> = Vec::new();
        let mut first_error = None;
        let mut cwd_root = None;
        // Two `--path`s (or two saved entries) can resolve to the same root —
        // a plain repeat, or two spellings of one path. Opening it twice would
        // give the repo two tabs racing the same working copy, so keep the
        // first and drop the rest, exactly as `open_repository` does later.
        fn push_repo(targets: &mut Vec<BootTarget>, repository: Repository) {
            let duplicate = targets.iter().any(|target| match target {
                BootTarget::Repo(open) => open.root == repository.root,
                BootTarget::Remote(_) | BootTarget::Pr(_) | BootTarget::Diff(_) => false,
            });
            if !duplicate {
                targets.push(BootTarget::Repo(repository));
            }
        }
        if cli.requested_paths().next().is_some() {
            for path in cli.requested_paths() {
                if let Some(spec) =
                    diffui_core::forge::ForgePr::parse_with(&path.to_string_lossy(), &boot_forges)
                {
                    if !targets
                        .iter()
                        .any(|target| matches!(target, BootTarget::Pr(open) if *open == spec))
                    {
                        targets.push(BootTarget::Pr(spec));
                    }
                    continue;
                }
                if let Some(target) = remote_target(&path.to_string_lossy()) {
                    remote_opens.push(target);
                    continue;
                }
                // `-`, or a patch file (see `opened::patch_origin`).
                if let Some(origin) = crate::opened::patch_origin(path) {
                    targets.push(BootTarget::Diff(diffui_core::patch::DiffInput::Patch(
                        origin,
                    )));
                    continue;
                }
                match prepare_repository(path) {
                    Ok(repository) => push_repo(&mut targets, repository),
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(format!("{error:#}"));
                        }
                    }
                }
            }
        } else {
            for path in &saved.open_repos {
                if let Some(target) = remote_target(path) {
                    if !targets
                        .iter()
                        .any(|open| matches!(open, BootTarget::Remote(open) if *open == target))
                    {
                        targets.push(BootTarget::Remote(target));
                    }
                } else if let Ok(repository) = prepare_repository(Path::new(path)) {
                    push_repo(&mut targets, repository);
                }
            }
            // A Finder/Dock launch starts in `/`, which is never what the user
            // meant to open.
            if let Ok(cwd) = std::env::current_dir()
                && cwd.parent().is_some()
                && let Ok(repository) = prepare_repository(&cwd)
            {
                cwd_root = Some(repository.root.to_string_lossy().into_owned());
                push_repo(&mut targets, repository);
            }
        }

        // Focus the repository the terminal is in, else the tab that was
        // active last session (matched by repo root), else the first.
        let active_index = cwd_root
            .as_deref()
            .or(saved.active_repo.as_deref())
            .and_then(|active| {
                targets.iter().position(|target| match target {
                    BootTarget::Repo(repository) => repository.root.to_string_lossy() == active,
                    BootTarget::Remote(target) => target.to_string() == active,
                    BootTarget::Pr(_) | BootTarget::Diff(_) => false,
                })
            })
            .unwrap_or(0);

        let repo_layouts = crate::window_state::RepoLayouts::from_saved(&saved);

        let mut next_tab_id = 0u64;
        let mut tabs = Vec::with_capacity(targets.len());
        for target in &targets {
            let (owner, name, source, state) = match target {
                BootTarget::Repo(repository) => {
                    let (owner, name) = repo_label(&repository.root);
                    let source = TabSource::Repo {
                        vcs: repository.vcs,
                        root: repository.root.clone(),
                        host: None,
                    };
                    let state = repo_layouts.tab_state(repository.clone());
                    (owner, name, source, state)
                }
                BootTarget::Remote(target) => {
                    // The kind isn't saved: the server's answer corrects it.
                    let repository = Repository {
                        root: PathBuf::from(&target.path),
                        vcs: Vcs::Jj,
                        scope: PathBuf::new(),
                    };
                    let (_, name) = repo_label(&repository.root);
                    let source = TabSource::Repo {
                        vcs: repository.vcs,
                        root: repository.root.clone(),
                        host: Some(target.host.clone()),
                    };
                    let state = repo_layouts.remote_tab_state(
                        &target.to_string(),
                        repository,
                        target.host.clone(),
                    );
                    (target.host.0.clone(), name, source, state)
                }
                BootTarget::Pr(spec) => (
                    spec.owner.clone(),
                    spec.label(),
                    TabSource::ForgePr(spec.clone()),
                    TabState::unloaded(None, Some(String::new())),
                ),
                BootTarget::Diff(input) => {
                    let (owner, name) = crate::opened::tab_label(input);
                    (
                        owner,
                        name,
                        TabSource::Diff(input.clone()),
                        TabState::unloaded_pr(),
                    )
                }
            };
            let id = TabId(next_tab_id);
            next_tab_id += 1;
            tabs.push(Tab {
                id,
                owner,
                name,
                source,
                state,
            });
        }

        let active = if targets.is_empty() { 0 } else { active_index };
        // Only an explicit `--path` that failed to resolve surfaces an error,
        // and only when it left us with nothing open — the welcome screen is
        // where it's shown.
        let mut no_tab = TabState::empty();
        if tabs.is_empty()
            && let Some(error) = &first_error
        {
            no_tab.session.status = LoadStatus::Failed(error.clone());
        }

        // Recent-repos MRU: prior history from disk, with the repos opening this
        // session promoted to the front (newest first) so they're remembered
        // even after they're later closed. PR tabs aren't paths, so they stay out.
        let mut recent_repos = saved.recent_repos.clone();
        for target in targets.iter().rev() {
            let key = match target {
                BootTarget::Repo(repository) => repository.root.to_string_lossy().into_owned(),
                BootTarget::Remote(target) => target.to_string(),
                BootTarget::Pr(_) | BootTarget::Diff(_) => continue,
            };
            recent_repos.retain(|root| root != &key);
            recent_repos.insert(0, key);
        }
        recent_repos.truncate(RECENT_REPOS_MAX);

        // Every tab starts as a blank `unloaded` shell; the load below fills the
        // active one in (and streams the rest). Inactive tabs load on first
        // activation.
        let mut app = Self {
            app_focused: true,
            selected_theme: config.theme,
            system_theme: cx.window_appearance().into(),
            sidebar_width,
            file_nav_width,
            diff_wrap: saved.diff_wrap.unwrap_or(true),
            diff_split: saved.diff_split.unwrap_or(false),
            commit_details_collapsed: saved.commit_details_collapsed.unwrap_or(false),
            text_views: crate::review::TextViews {
                markdown_raw: saved.markdown_raw.unwrap_or(false),
                messages_rendered: saved.messages_rendered.unwrap_or(false),
            },
            svg_source: false,
            media: Default::default(),
            sidebar_min_width,
            settings_section: Default::default(),
            window_size,
            restored_window_size: window_size,
            window_position,
            window_mode: saved.mode,
            window_display,
            geometry_dirty_since: None,
            config,
            config_files,
            recents: Recents::load(&registry),
            registry,
            keymap,
            user_config,
            user_runs: Default::default(),
            ai: Default::default(),
            modes: Vec::new(),
            focus_before_modes: None,
            sidebar_file_reveal_token: 0,
            scroll_restore_token: 0,
            document_version: 0,
            sidebar_file_cache: Default::default(),
            tabs,
            active,
            no_tab,
            next_tab_id,
            next_document_id: 0,
            recent_repos,
            repo_layouts,
            next_activity_id: 0,
            hovered: None,
            panel_peek: None,
            tab_strip: Default::default(),
            tab_mru: Vec::new(),
            modifiers: keyboard::Modifiers::default(),
            toasts: Vec::new(),
            next_toast_id: 0,
            window: None,
            background: Default::default(),
            palette_query: Default::default(),
            command_line_settle: Default::default(),
            panes: None,
            remote: Default::default(),
            forge: Default::default(),
            plugins,
            #[cfg(test)]
            renders: 0,
        };

        if let Some(error) = app.config_files.settings_error.clone() {
            app.push_sticky_toast("settings.toml ignored".to_owned(), &error);
        }
        if let Some(error) = app.config_files.config_error.clone() {
            app.push_sticky_toast("config.toml ignored, using defaults".to_owned(), &error);
        } else {
            app.report_command_problems(&problems);
        }
        app.start_plugins();
        if let Some(active) = app.active_tab_id() {
            app.record_tab_mru(active);
        }
        // Kicks the streaming load for whatever the active tab is: a repo walk,
        // a PR stream, or nothing when no tab opened.
        app.ensure_active_loaded();
        for problem in app.remote.problems.clone() {
            app.push_error_toast("Host ignored".to_owned(), &problem);
        }
        for target in remote_opens {
            app.open_remote(target, cx);
        }
        app.ensure_welcome_prompt(cx);
        app
    }

    /// Fold one repository event into the tab that asked for it.
    ///
    /// Routing is by job: a job belongs to exactly one tab's slot, so a result
    /// that outlives a tab switch still lands on its own tab, and one that
    /// outlives its tab entirely is dropped. The jobless events (the actor's
    /// handshake, an operation head moving, a working-tree edit) go to every
    /// tab on that repository.
    pub(crate) fn on_repo_event(&mut self, event: diffui_core::Event, cx: &mut Cx) {
        use diffui_core::Payload;

        if let Payload::Ready {
            handle,
            capabilities,
        } = event.payload
        {
            for index in 0..self.tabs.len() {
                if self.tabs[index].repo_id().as_ref() != Some(&event.repo) {
                    continue;
                }
                let id = self.tabs[index].id;
                let state = &mut self.tabs[index].state;
                // The scope is per tab (a repo opened at a subdirectory), so
                // narrow the shared handle rather than using it verbatim.
                let scope = state
                    .repository
                    .as_ref()
                    .map(|repository| repository.scope.clone())
                    .unwrap_or_default();
                state.handle = Some(handle.with_scope(scope));
                state.session.repo = Some(event.repo.clone());
                state.session.capabilities = capabilities;
                if let Some(opened) = handle.remote().map(|remote| &remote.opened) {
                    crate::remote::answered(&mut self.tabs[index], opened);
                }
                let state = &mut self.tabs[index].state;
                // Before anything loads: the mode picks what a snapshot does,
                // and the actor goes by jj's setting alone until told.
                let effects = state.session.set_refresh_mode(self.config.refresh);
                self.run_effects(id, effects);
                // Only the tab on screen loads now; the rest load when they are
                // first activated, as they always have. Their actors are up
                // either way, so the switch is instant.
                if self.is_active(id) {
                    self.start_tab_load(id);
                }
            }
            // The jj on this machine's PATH says nothing about another's.
            if capabilities.mutate && handle.remote().is_none() {
                crate::jj_version::check_once(cx);
            }
            return;
        }
        if self.on_link_event(&event) {
            return;
        }

        let Some(tab) = self.route_event(&event) else {
            return;
        };
        let Some(event) = self.take_conflict_job(tab, event, cx) else {
            return;
        };
        let Some(event) = self.history_event(tab, event, cx) else {
            return;
        };
        // A mutation is both the frontend's and the projection's — it owns an
        // activity row *and* a slot — so its event comes back for the second.
        let Some(event) = self.take_own_job(tab, event, cx) else {
            return;
        };
        // Read the draft's destination off the store this event is about to
        // replace, so it can be re-found by commit id afterwards.
        let candidate = self.draft_candidate_commit(tab);
        // `apply` consumes the event; a diff landing is the trigger for a
        // deferred "Edit description", so note it while the payload is here.
        let diff_landed = matches!(event.payload, Payload::DiffLoaded { .. });
        let Some(target) = self.tab_mut(tab) else {
            return;
        };
        // More of a diff that arrives in parts slots into the tree's order,
        // which moves the files listed after it: the selected file is kept
        // by its path, not by where it was.
        let selected_path = match &event.payload {
            Payload::DiffPart { .. } | Payload::DiffLoaded { .. } => target
                .session
                .diff_streaming()
                .then(|| target.session.document.files.get(target.selected_file))
                .flatten()
                .map(|file| file.path.clone()),
            _ => None,
        };
        // A browsed working copy re-lists when a snapshot lands that moved it,
        // or one a refresh asked for: ignored files never move it, and an
        // open `target/` should still track the disk.
        let relist_source = match &event.payload {
            Payload::SnapshotDone {
                job,
                origin,
                snapshot,
                ..
            } => {
                target.session.owns_job(*job)
                    && (matches!(origin, RefreshOrigin::Focus)
                        || target
                            .session
                            .repository_snapshot
                            .as_ref()
                            .is_none_or(|known| known.fingerprint != snapshot.fingerprint))
            }
            _ => false,
        };
        let effects = target.session.apply(event);
        let replaced = effects
            .iter()
            .any(|effect| matches!(effect, diffui_core::Effect::GraphReplaced));
        self.run_effects(tab, effects);
        if let Some(path) = selected_path
            && let Some(target) = self.tab_mut(tab)
            && let files = &target.session.document.files
            && files
                .get(target.selected_file)
                .is_none_or(|file| file.path != path)
            && let Some(index) = files.iter().position(|file| file.path == path)
        {
            target.selected_file = index;
        }
        if replaced {
            self.rearm_draft_candidate(tab, candidate);
        }
        if diff_landed {
            self.open_pending_description_edit(tab, cx);
        }
        if relist_source {
            self.refresh_source_if_working_copy(tab, cx);
        }
        self.drain_queued_mutation(tab);
    }

    /// Open the editor a context-menu "Edit description" is still waiting on.
    ///
    /// The command browses to its revision first and parks the target in
    /// `pending_description_edit`; the editor can only open once that
    /// revision's details are on screen, which is the diff landing. A tab that
    /// is off screen keeps the pending target instead of losing it — the
    /// editor is a focused control, so opening it under another tab would take
    /// the keyboard from what the user is looking at. Activation retries.
    pub(crate) fn open_pending_description_edit(&mut self, tab: TabId, cx: &mut Cx) {
        if !self.is_active(tab) {
            return;
        }
        let state = self.active();
        let Some(pending) = state.pending_description_edit.clone() else {
            return;
        };
        if state.session.selected_revision != pending {
            return;
        }
        self.active_mut().pending_description_edit = None;
        let commit = std::mem::take(&mut self.active_mut().pending_commit);
        self.open_description_editor(cx);
        if commit && let Some(editor) = self.active_mut().description_editor_mut() {
            editor.commit = true;
        }
    }

    /// The commit id under `tab`'s draft destination candidate, if it has one.
    /// Read before a graph swap so the candidate can survive it.
    fn draft_candidate_commit(&self, tab: TabId) -> Option<String> {
        let state = self.tabs.iter().find(|candidate| candidate.id == tab)?;
        let index = state.state.op_draft()?.draft.candidate?;
        Some(
            state
                .state
                .session
                .commits
                .row(index)
                .commit_id()
                .to_owned(),
        )
    }

    /// Re-find the draft's destination in the replaced graph. A candidate whose
    /// commit is no longer in the loaded set stays dropped: the draft is still
    /// live, but its destination has to be picked again rather than silently
    /// becoming whatever row now sits at that index.
    fn rearm_draft_candidate(&mut self, tab: TabId, commit_id: Option<String>) {
        let Some(commit_id) = commit_id else { return };
        let Some(state) = self.tab_mut(tab) else {
            return;
        };
        let Some(index) = state
            .session
            .commits
            .iter()
            .position(|row| row.commit_id() == commit_id)
        else {
            return;
        };
        if let Some(draft) = state.op_draft_mut() {
            draft.draft.candidate = Some(index);
        }
    }

    /// Which tab an event belongs to. A job names one tab; a jobless event
    /// belongs to whichever tab views that repository (the first, since the
    /// open path keeps one tab per root).
    ///
    /// The repository is checked either way. Job ids are minted process-wide,
    /// so a job alone would be enough — but only as long as that stays true,
    /// and an event delivered to a tab on another repository is the kind of
    /// mix-up that shows up as one repo's diff under another's rows.
    fn route_event(&self, event: &diffui_core::Event) -> Option<TabId> {
        let on_this_repo = |tab: &&Tab| tab.repo_id().as_ref() == Some(&event.repo);
        match event.job() {
            Some(job) => self
                .tabs
                .iter()
                .filter(on_this_repo)
                .find(|tab| {
                    tab.state.session.owns_job(job)
                        || tab.state.jobs.owns(job)
                        || tab.state.changes.conflicts.owns(job)
                        || tab.state.history.owns(job)
                })
                .map(|tab| tab.id),
            None => self.tabs.iter().find(on_this_repo).map(|tab| tab.id),
        }
    }

    /// Finish a job the tab issued itself: previews, the source browser,
    /// fetches, mutations and file pairs. Hands the event back when the
    /// projection must see it too: when it isn't one of these, and for a
    /// mutation, whose slot the projection also holds.
    fn take_own_job(
        &mut self,
        tab: TabId,
        event: diffui_core::Event,
        cx: &mut Cx,
    ) -> Option<diffui_core::Event> {
        use diffui_core::Payload;

        let Some(job) = event.job() else {
            return Some(event);
        };
        let Some(pending) = self.tab_mut(tab).and_then(|state| state.jobs.take(job)) else {
            return Some(event);
        };
        let handed_back = matches!(pending, Pending::Mutation(_)).then(|| event.clone());
        match event.payload {
            Payload::Failed { error, .. } => self.fail_own_job(tab, job, pending, error, cx),
            Payload::Cancelled { .. } => self.cancel_own_job(tab, job, pending, cx),
            payload => self.finish_own_job(tab, job, pending, payload, cx),
        }
        handed_back
    }

    /// A job the tab issued answered. An answer of another shape than the job
    /// asked for can't happen; it is dropped with the job.
    fn finish_own_job(
        &mut self,
        tab: TabId,
        job: diffui_core::JobId,
        pending: Pending,
        payload: diffui_core::Payload,
        cx: &mut Cx,
    ) {
        use diffui_core::Payload;

        match (pending, payload) {
            (
                Pending::Preview,
                Payload::PreviewDone {
                    simulation, graph, ..
                },
            ) => self.apply_draft_preview(tab, Ok((simulation, graph))),
            (Pending::TrunkRebase(op), Payload::PreviewDone { simulation, .. }) => {
                self.finish_trunk_preview(tab, op, Ok(&simulation))
            }
            (
                Pending::Tree(_),
                Payload::TreeListed {
                    revision, entries, ..
                },
            ) => self.apply_source_tree(tab, revision, Ok(entries)),
            (Pending::File(_), Payload::FileRead { path, file, .. }) => {
                self.apply_source_file(tab, path, Ok(file))
            }
            (Pending::Fetch(activity, target), Payload::FetchDone { outcome, .. }) => {
                self.finish_fetch(tab, activity, target, Ok(outcome))
            }
            (Pending::Mutation(pending), Payload::MutationDone { outcome, .. }) => {
                self.finish_mutation(tab, pending, Ok(outcome))
            }
            (Pending::BookmarkCheck(pending), Payload::BookmarkChecked { backwards, .. }) => {
                self.apply_bookmark_check(tab, pending, Ok(backwards))
            }
            (
                Pending::FilePair(document_id, file_index),
                Payload::FilePairRead { old, new, .. },
            ) => self.apply_file_pair(tab, document_id, file_index, old, new, cx),
            (Pending::CommandRevset(_), Payload::RevsetResolved { revset, result, .. }) => {
                self.command_revset_resolved(tab, job, &revset, result, cx)
            }
            (Pending::LineRevset(line, _), Payload::RevsetResolved { revset, result, .. }) => {
                self.line_revset_resolved(tab, line, job, &revset, result, cx)
            }
            (Pending::RevsetField(_), Payload::RevsetResolved { revset, result, .. }) => {
                self.revset_field_resolved(tab, &revset, result)
            }
            (Pending::Cli(activity), Payload::CliOutput { lines, .. }) => {
                if let Some(state) = self.tab_mut(tab) {
                    state.jobs.issue(job, Pending::Cli(activity));
                }
                self.cli_output(tab, job, &lines);
            }
            (Pending::Cli(activity), Payload::CliExited { code, .. }) => {
                self.finish_cli_run(tab, job, activity, crate::cli_output::Exit::Code(code))
            }
            (Pending::DetailCopy(field, fallback), Payload::DetailsLoaded { details, .. }) => {
                crate::write_clipboard(format_detail(&details, field).unwrap_or(fallback), cx)
            }
            (Pending::Forge(query), payload) => self.forge_job_done(tab, query, payload, cx),
            (Pending::CommitSearch(_), Payload::CommitsFound { hits, .. }) => {
                self.palette_history_found(tab, job, hits)
            }
            // A fetch or mutation reporting how far it got: the job runs on.
            (Pending::Fetch(activity, target), Payload::Progress { loaded, total, .. }) => {
                if let Some(state) = self.tab_mut(tab) {
                    state.jobs.issue(job, Pending::Fetch(activity, target));
                }
                if let Some(log) = self.activity_log_for(tab) {
                    log.set_progress(activity, loaded, total);
                }
            }
            (Pending::Mutation(pending), Payload::Progress { loaded, total, .. }) => {
                let activity = pending.activity_id;
                if let Some(state) = self.tab_mut(tab) {
                    state.jobs.issue(job, Pending::Mutation(pending));
                }
                if let Some(log) = self.activity_log_for(tab) {
                    log.set_progress(activity, loaded, total);
                }
            }
            _ => {}
        }
    }

    /// A job the tab issued failed. Each kind has its own recovery — an
    /// immutable rejection re-raises the confirmation, a preview just vanishes
    /// — so they can't share the projection's generic failure path.
    fn fail_own_job(
        &mut self,
        tab: TabId,
        job: diffui_core::JobId,
        pending: Pending,
        error: diffui_core::RepoError,
        cx: &mut Cx,
    ) {
        match pending {
            Pending::Preview => self.apply_draft_preview(tab, Err(error.to_string())),
            Pending::TrunkRebase(op) => self.finish_trunk_preview(tab, op, Err(error.to_string())),
            Pending::Tree(revision) => {
                self.apply_source_tree(tab, revision, Err(error.to_string()))
            }
            Pending::File(path) => self.apply_source_file(tab, path, Err(error.to_string())),
            Pending::Fetch(activity, target) => {
                self.finish_fetch(tab, activity, target, Err(error.to_string()))
            }
            Pending::Mutation(pending) => self.finish_mutation(tab, pending, Err(error)),
            // The ancestry check failed, so we can't tell a backwards move from
            // a fast-forward; `apply_bookmark_check` refuses the move.
            Pending::BookmarkCheck(pending) => {
                self.apply_bookmark_check(tab, pending, Err(error.to_string()))
            }
            // A file-pair read that failed leaves its file unhighlighted, but the
            // queue must still advance — otherwise two failures wedge it at the
            // concurrency limit and nothing else is ever highlighted.
            Pending::FilePair(document_id, _) => self.release_file_pair(tab, document_id),
            // Settled as a refusal, so an Enter waiting on it doesn't wait forever.
            Pending::CommandRevset(revset) => {
                let refused = Err(diffui_core::RevsetError::new(error.to_string()));
                self.command_revset_resolved(tab, job, &revset, refused, cx)
            }
            Pending::LineRevset(line, revset) => {
                let refused = Err(diffui_core::RevsetError::new(error.to_string()));
                self.line_revset_resolved(tab, line, job, &revset, refused, cx)
            }
            Pending::RevsetField(revset) => {
                let refused = Err(diffui_core::RevsetError::new(error.to_string()));
                self.revset_field_resolved(tab, &revset, refused)
            }
            Pending::Cli(activity) => {
                let exit = crate::cli_output::Exit::Failed(error.to_string());
                self.finish_cli_run(tab, job, activity, exit)
            }
            // Copy what the graph knows instead.
            Pending::DetailCopy(_, fallback) => crate::write_clipboard(fallback, cx),
            Pending::Forge(query) => self.forge_job_failed(tab, query, error.to_string()),
            // The loaded rows' hits stay; only the searching state goes.
            Pending::CommitSearch(needle) => {
                tracing::warn!(%needle, %error, "the history search failed");
                self.palette_history_found(tab, job, Vec::new())
            }
        }
    }

    /// A job the tab issued was cancelled: resolve whatever row was showing
    /// it. A cancelled fetch or mutation left "Running" spins in the log
    /// forever, and calling it "Done" would claim work that never happened.
    fn cancel_own_job(
        &mut self,
        tab: TabId,
        job: diffui_core::JobId,
        pending: Pending,
        cx: &mut Cx,
    ) {
        let mut note = "Canceled".to_owned();
        let activity = match pending {
            Pending::Fetch(activity, _) => activity,
            Pending::Mutation(pending) => {
                // A git push killed halfway may have moved some of the
                // remote's refs; nothing local records them, so only a fetch
                // can tell.
                if pending.op.pushes() {
                    note = "Canceled. If the push had started, the remote may have taken \
                            part of it: fetch to see where it ended up"
                        .to_owned();
                }
                pending.activity_id
            }
            Pending::BookmarkCheck(pending) => pending.activity_id,
            Pending::Cli(activity) => {
                return self.finish_cli_run(tab, job, activity, crate::cli_output::Exit::Cancelled);
            }
            // Settled, so a line run from `diffui ctl jj` answers and a
            // submission doesn't wait on a read that won't come.
            Pending::LineRevset(line, revset) => {
                let refused = Err(diffui_core::RevsetError::new("Canceled".to_owned()));
                return self.line_revset_resolved(tab, line, job, &revset, refused, cx);
            }
            Pending::Forge(query) => {
                return self.forge_job_failed(tab, query, "canceled".to_owned());
            }
            Pending::Preview
            | Pending::FilePair(..)
            | Pending::TrunkRebase(_)
            | Pending::Tree(_)
            | Pending::File(_)
            | Pending::CommandRevset(_)
            | Pending::RevsetField(_)
            | Pending::CommitSearch(_)
            | Pending::DetailCopy(..) => return,
        };
        if let Some(log) = self.activity_log_for(tab) {
            log.finish(activity, activity::ActivityStatus::Cancelled, Some(note));
        }
    }

    /// A highlight job ended without sources: free its place in the queue.
    fn release_file_pair(&mut self, tab: TabId, document_id: u64) {
        if let Some(state) = self.tab_mut(tab) {
            state.session.highlight_in_flight = state.session.highlight_in_flight.saturating_sub(1);
            self.spawn_highlights(document_id);
        }
    }

    /// Carry out what the projection asked for. Commands go straight down the
    /// actor's channel; the answer comes back through the repository loop.
    pub(crate) fn run_effects(&mut self, tab: TabId, effects: Vec<diffui_core::Effect>) {
        use diffui_core::{Effect, session::Activity};

        let is_active = self.is_active(tab);
        for effect in effects {
            match effect {
                Effect::Send(command) => {
                    if let Some(handle) = self.tab_mut(tab).and_then(|t| t.handle.clone()) {
                        handle.send(command);
                    }
                }
                Effect::RepaintDocument => {
                    let document_id = self.allocate_document_id();
                    if let Some(target) = self.tab_mut(tab) {
                        target.session.reset_highlights(document_id);
                        target.selected_file = target
                            .selected_file
                            .min(target.session.document.files.len().saturating_sub(1));
                    }
                    self.refind_tab(tab);
                    if is_active {
                        self.document_version = self.document_version.wrapping_add(1);
                    }
                    self.spawn_highlights(document_id);
                }
                Effect::GraphReplaced => {
                    // Every row index is stale. Drop the draft's destination
                    // candidate; the event path re-finds it by commit id when
                    // the commit is still in the new graph.
                    if let Some(draft) = self.tab_mut(tab).and_then(|t| t.op_draft_mut()) {
                        draft.draft.candidate = None;
                        draft.hover_spot = None;
                        draft.preview = DraftPreviewState::Idle;
                        draft.preview_request = None;
                        draft.graph = None;
                    }
                }
                Effect::RevealSelection => {
                    if let Some(target) = self.tab_mut(tab) {
                        target.revision_reveal_token = target.revision_reveal_token.wrapping_add(1);
                    }
                }
                Effect::Activity(Activity::LoadFinished { ok, detail }) => {
                    let status = if ok {
                        activity::ActivityStatus::Done
                    } else {
                        activity::ActivityStatus::Error
                    };
                    if let Some(target) = self.tab_mut(tab) {
                        target.finish_load_activity(status, detail);
                    }
                }
                Effect::Activity(Activity::Toast { title, body, .. }) => {
                    self.push_error_toast(title, &body);
                }
                Effect::Activity(Activity::Note(note)) => {
                    if let Some(log) = self.activity_log_for(tab) {
                        log.note(note);
                    }
                }
            }
        }
    }

    /// With no repository open the welcome screen *is* the open prompt, so
    /// its state has to exist whenever there are no tabs — and the field
    /// takes the keyboard the moment the screen appears.
    pub(crate) fn ensure_welcome_prompt(&mut self, cx: &mut Cx) {
        if !self.tabs.is_empty() || self.open_repo_dialog().is_some() {
            return;
        }
        self.push_mode(Mode::OpenRepo(OpenRepoDialog::default()));
        crate::input::focus(tab_bar::OPEN_REPO_INPUT_ID, cx);
    }

    /// Carry out one user intent, whichever producer resolved it.
    ///
    /// This is the only place an intent is executed. A handler that needs
    /// another intent's work calls the helper both of them share, so a fix
    /// lands once.
    pub(crate) fn perform(&mut self, action: Action, cx: &mut Cx) {
        match action {
            // ── Revisions ───────────────────────────────────────────────
            Action::SelectRevision(selection) => self.select_revision(selection),
            Action::JumpToResult(item) => {
                if let Some(change_id) = change_id_for_recents(&item, self) {
                    self.recents.push_revision(change_id);
                    self.recents.save();
                }
                self.jump_to_revision_ref(&item)
            }
            Action::ClearMultiSelection => {
                self.active_mut().revision_multi_selection.clear();
                // A span is the marks shown as one diff; it goes with them.
                if self.active().session.span.is_some() {
                    self.perform_compare(crate::compare::CompareAction::Exit);
                }
            }
            Action::Mutate(op) => self.start_mutation_op(op),
            Action::ConfirmMutation(op) => self.confirm_mutation_op(op),
            Action::StartDraft { kind, source } => self.start_draft(kind, source, cx),
            Action::EditDescription { target } => {
                let target =
                    target.unwrap_or_else(|| self.active().session.selected_revision.clone());
                self.edit_description(target, cx)
            }
            Action::SaveDescription => self.save_description(),
            Action::RunUserCommand { command, tab, arg } => {
                self.start_user_command(command, tab, arg, cx)
            }
            Action::RunPluginCommand { command, tab, arg } => {
                self.run_plugin_command(command, tab, arg)
            }
            Action::Plugin(action) => self.update_plugins(action, cx),
            Action::Host(action) => self.update_host_page(action, cx),
            Action::Ai(action) => self.update_ai(action, cx),
            Action::StopGenerating => self.stop_generating(),
            Action::ReloadCommands => {
                if let Err(error) = self.reload_commands() {
                    self.push_error_toast("config.toml didn't load", &error);
                }
            }
            Action::CancelDescription => {
                if self
                    .active()
                    .description_editor()
                    .is_some_and(|editor| editor.saving_activity.is_none())
                {
                    self.stop_generating();
                    self.active_mut().pop_mode(ModeKind::Description);
                    self.active_mut().pending_description_edit = None;
                }
            }
            Action::BrowseSource { revision, path } => self.open_source_browser(revision, path),

            // ── Files ───────────────────────────────────────────────────
            Action::SelectFile(index) => {
                if index < self.active().session.document.files.len() {
                    self.active_mut().selected_file = index;
                    self.reveal_selected_file_in_tree();
                    scroll_sidebar_to_file(self);
                }
            }
            Action::SelectNextFile => {
                if self.active().main_view == MainView::Notes {
                    return self.on_notes(crate::notes::NotesMsg::StackStep(1), cx);
                }
                if self.active().main_view == MainView::Source {
                    return self.source_select_neighbor(1);
                }
                let target = self.active_mut();
                if !target.session.document.files.is_empty() {
                    target.selected_file = (target.selected_file + 1)
                        .min(target.session.document.files.len().saturating_sub(1));
                    self.reveal_selected_file_in_tree();
                    scroll_sidebar_to_file(self);
                }
            }
            Action::SelectPreviousFile => {
                if self.active().main_view == MainView::Notes {
                    return self.on_notes(crate::notes::NotesMsg::StackStep(-1), cx);
                }
                if self.active().main_view == MainView::Source {
                    return self.source_select_neighbor(-1);
                }
                let target = self.active_mut();
                let previous = target.selected_file.saturating_sub(1);
                if previous != target.selected_file {
                    target.selected_file = previous;
                    self.reveal_selected_file_in_tree();
                    scroll_sidebar_to_file(self);
                }
            }
            Action::JumpToFile(path) => {
                self.jump_to_file_path(&path);
            }

            // ── Target mode ─────────────────────────────────────────────
            Action::DraftCandidate(delta) => self.move_draft_candidate(delta, cx),
            Action::DraftPlacement(placement) => self.set_draft_placement(placement, cx),
            Action::DraftApplyPlacement(placement) => {
                // With a keyboard candidate armed, `o`/`a`/`b` applies right
                // away (jjui's flow); before that they just flip the toggle.
                let candidate = self.active().op_draft().and_then(|ui| ui.draft.candidate);
                match candidate.and_then(|index| self.selection_at_index(index)) {
                    Some(target) => self.confirm_draft_on(target, Some(placement)),
                    None => self.set_draft_placement(placement, cx),
                }
            }
            Action::DraftConfirm => {
                if let Some(op) = self
                    .active()
                    .op_draft()
                    .and_then(|ui| ui.draft.op_from_sources())
                {
                    self.hold_applied_preview();
                    self.active_mut().pop_mode(ModeKind::Draft);
                    return self.start_mutation_op(op);
                }
                let Some(target) = self
                    .active()
                    .op_draft()
                    .and_then(|ui| ui.draft.candidate)
                    .and_then(|index| self.selection_at_index(index))
                else {
                    return;
                };
                self.confirm_draft_on(target, None)
            }
            Action::DraftCancel => {
                self.active_mut().pop_mode(ModeKind::Draft);
            }
            Action::DraftToggleSource => {
                let Some(target) = self
                    .active()
                    .op_draft()
                    .and_then(|ui| ui.draft.candidate)
                    .and_then(|index| self.selection_at_index(index))
                else {
                    return;
                };
                self.draft_toggle_source(target, cx)
            }

            // ── Overlays ────────────────────────────────────────────────
            Action::OpenPalette => self.open_palette(cx),
            Action::OpenPaletteWith(query) => self.open_palette_with(query, cx),
            Action::ClosePalette => {
                self.pop_mode(ModeKind::Palette);
            }
            Action::TogglePalette => {
                if self.palette().is_some() {
                    self.pop_mode(ModeKind::Palette);
                } else {
                    self.open_palette(cx)
                }
            }
            Action::PalettePop => {
                let popped = self.palette_mut().map(|state| state.pop());
                match popped {
                    Some(true) => crate::input::focus(palette::PALETTE_INPUT_ID, cx),
                    Some(false) => {
                        self.pop_mode(ModeKind::Palette);
                    }
                    None => {}
                }
            }
            Action::PaletteMove(delta) => self.palette_move(delta, cx),
            Action::PaletteActions if self.command_line().is_some() => {
                self.command_line_complete(cx).unwrap_or(())
            }
            Action::PaletteActions => {
                let Some(mut state) = self.take_palette() else {
                    return;
                };
                let pushed = state.push_actions(self);
                self.push_mode(Mode::Palette(state));
                if pushed {
                    crate::input::focus(palette::PALETTE_INPUT_ID, cx);
                }
            }
            Action::OpenFind => self.open_find(cx),
            Action::CloseFind => {
                self.active_mut().pop_mode(ModeKind::Find);
            }
            Action::FindNext => {
                self.find_advance(1);
            }
            Action::FindPrevious => {
                self.find_advance(-1);
            }
            Action::OpenRepoDialog if self.tabs.is_empty() => {
                // The welcome screen already shows the prompt inline.
                crate::input::focus(tab_bar::OPEN_REPO_INPUT_ID, cx)
            }
            Action::OpenRepoDialog => {
                // Mutually exclusive with the other overlays: they share one
                // keyboard, and stacking them makes each look broken.
                self.pop_mode(ModeKind::Palette);
                self.active_mut().pop_mode(ModeKind::Find);
                self.push_mode(Mode::OpenRepo(OpenRepoDialog::default()));
                crate::input::focus(tab_bar::OPEN_REPO_INPUT_ID, cx)
            }
            Action::CloseRepoDialog => {
                // On the welcome screen the prompt is the page, not a dialog:
                // there is nothing behind it to return to.
                if !self.tabs.is_empty() {
                    self.pop_mode(ModeKind::OpenRepo);
                }
            }
            #[cfg(target_os = "macos")]
            Action::ChooseRepoFolder => self.choose_repo_folder(cx),
            Action::SubmitRepoDialog => {
                let Some(dialog) = self.open_repo_dialog() else {
                    return;
                };
                match dialog.selected {
                    Some(row) => self.open_repo_pick_row(row, cx),
                    None => {
                        let path = dialog.path.clone();
                        self.open_repository(&path, cx)
                    }
                }
            }
            Action::OpenRepoMove(delta) => {
                let len = self.open_repo_row_count();
                if let Some(dialog) = self.open_repo_dialog_mut() {
                    dialog.selected = (len > 0).then(|| match dialog.selected {
                        Some(row) => (row as i32 + delta).rem_euclid(len as i32) as usize,
                        None if delta < 0 => len - 1,
                        None => 0,
                    });
                }
            }
            Action::OpenRepoComplete => self.open_repo_complete(cx),
            Action::OpenRepoPick(row) => self.pick_open_repo_suggestion(row, cx),
            Action::OpenRepo(path) => self.open_repository(&path, cx),
            Action::OpenRecent(key) => self.open_recent(&key, cx),
            Action::OpenRepoHosts => {
                // What a transport finds can have changed since it loaded.
                self.refresh_found_hosts();
                if let Some(dialog) = self.open_repo_dialog_mut() {
                    dialog.picking_host = !dialog.picking_host;
                    dialog.selected = None;
                }
                crate::input::focus(tab_bar::OPEN_REPO_INPUT_ID, cx)
            }
            Action::OpenRepoHost(host) => self.set_open_repo_host(host, cx),
            Action::ReconnectHost => self.reconnect_host(),
            Action::RemoveRecentRepo(path) => {
                self.recent_repos.retain(|recent| recent != &path);
                self.mark_geometry_dirty();
            }
            Action::ClearRecentRepos => {
                self.recent_repos.clear();
                self.mark_geometry_dirty();
            }
            Action::ToggleActivityPopover => {
                if self.activity_popover_open() {
                    self.pop_mode(ModeKind::ActivityPopover);
                } else {
                    self.pop_mode(ModeKind::Menu);
                    self.push_mode(Mode::ActivityPopover);
                }
            }
            Action::CloseActivityPopover => {
                self.pop_mode(ModeKind::ActivityPopover);
            }
            Action::ToggleTabList(anchor) => {
                if self.mode(ModeKind::TabList).is_some() {
                    self.pop_mode(ModeKind::TabList);
                } else {
                    self.pop_mode(ModeKind::Menu);
                    self.pop_mode(ModeKind::ActivityPopover);
                    self.push_mode(Mode::TabList(anchor));
                }
            }
            Action::CloseTabList => {
                self.pop_mode(ModeKind::TabList);
            }
            Action::ClearActivities => {
                self.active_mut().activities.clear_finished();
            }
            Action::DismissMenu => {
                self.pop_mode(ModeKind::Menu);
            }
            Action::ToggleShortcuts => self.toggle_shortcuts(),
            Action::CloseShortcuts => {
                self.pop_mode(ModeKind::Shortcuts);
            }
            Action::OpenSettings => self.open_settings(),
            Action::SettingsSection(section) => self.show_settings_section(section),
            Action::CloseSettings => {
                self.pop_mode(ModeKind::Settings);
                self.plugins.page = None;
                self.close_host_page();
            }
            Action::ConfirmAccept => {
                let Some(Mode::Confirm(dialog)) = self.pop_mode(ModeKind::Confirm) else {
                    return;
                };
                match dialog.pending {
                    crate::Held::Mutation(pending) => self.run_mutation(pending),
                    crate::Held::Command(run) => self.user_run_confirmed(run, true, cx),
                }
            }
            Action::ConfirmCancel => {
                let Some(Mode::Confirm(dialog)) = self.pop_mode(ModeKind::Confirm) else {
                    return;
                };
                let pending = match dialog.pending {
                    crate::Held::Mutation(pending) => pending,
                    crate::Held::Command(run) => return self.user_run_confirmed(run, false, cx),
                };
                // Resolve the held activity so it doesn't sit queued forever,
                // and as *cancelled* — a row that reads "Done" for something
                // that never ran is a lie the log can't be trusted after.
                if let Some(log) = self.activity_log_for(pending.tab_id) {
                    log.finish(
                        pending.activity_id,
                        activity::ActivityStatus::Cancelled,
                        Some("Canceled".to_owned()),
                    );
                }
                // A canceled describe-on-immutable leaves its editor open
                // and editable again (it was parked as "Saving…").
                if let Some(editor) = self.active_mut().description_editor_mut()
                    && editor.saving_activity == Some(pending.activity_id)
                {
                    editor.saving_activity = None;
                }
                self.marker_save_finished(pending.tab_id, pending.activity_id, false);
            }

            // ── Repository ──────────────────────────────────────────────
            Action::Refresh => {
                let Some(tab) = self.active_tab_id() else {
                    return;
                };
                if !self.active().session.capabilities.graph {
                    // A source without a graph (a pull request, a patch file,
                    // a compare) is read again, when it can be.
                    if self.active_actions().refresh {
                        let effects = self.active_mut().session.reload();
                        self.run_effects(tab, effects);
                    }
                    return;
                }
                // A manual refresh is a full reload: the user may have run an
                // external jj op since the last load. It also folds the disk
                // and updates a stale checkout in either refresh mode. An
                // up-to-date refresh that finds nothing changed is silent.
                let effects = self.active_mut().session.sync_disk();
                self.run_effects(tab, effects)
            }
            Action::Fetch(target) => self.start_fetch(target),
            Action::Undo => self.start_undo(),
            Action::Redo => self.start_redo(),
            Action::UpdateStaleWorkingCopy => {
                if let Some(tab) = self.active_tab_id() {
                    self.start_cli_run(tab, vec!["workspace".to_owned(), "update-stale".to_owned()])
                }
            }
            Action::UndoOperation(activity_id, operation_id) => {
                let Some(tab_id) = self.active_tab_id() else {
                    return;
                };
                // One-shot: clear the button so a second click can't
                // double-revert the same operation.
                if let Some(log) = self.activity_log_for(tab_id) {
                    log.clear_undo_op(activity_id);
                }
                self.start_mutation_op(mutations::MutationOp::Undo {
                    operation_id: Some(operation_id),
                })
            }
            Action::CancelActivity(activity_id) => {
                // The row finishes when the actor answers `Cancelled` (or
                // the job's own result, when it was already past the point
                // where a cancel counts).
                let Some(state) = self.active_tab_id().and_then(|tab| self.tab_mut(tab)) else {
                    return;
                };
                if let Some(job) = state.jobs.cancellable(activity_id)
                    && let Some(handle) = &state.handle
                {
                    handle.send(diffui_core::Command::Cancel { job });
                }
            }
            Action::SetRevset(expr) => {
                self.active_mut().session.revset = expr;
                self.evaluate_revset()
            }
            Action::SubmitRevset => self.submit_revset_field(cx),

            // ── View ────────────────────────────────────────────────────
            Action::ToggleWrap => {
                self.diff_wrap = !self.diff_wrap;
                // Wrap changes shaping, so drop the paragraph cache; the
                // height index re-keys off the flag itself. Persist with the
                // usual geometry debounce.
                self.document_version = self.document_version.wrapping_add(1);
                self.mark_geometry_dirty();
            }
            Action::SetSvgSource(source) => {
                // The previews stand in for rows, so the layout moves; the
                // widget re-keys its height index off the flag.
                self.svg_source = source;
            }
            Action::ToggleCommitDetails => {
                self.commit_details_collapsed = !self.commit_details_collapsed;
                self.mark_geometry_dirty();
            }
            Action::ToggleSplit => {
                self.diff_split = !self.diff_split;
                // Same cache discipline as the wrap toggle: column widths
                // change shaping, the height index re-keys off the flag.
                self.document_version = self.document_version.wrapping_add(1);
                self.mark_geometry_dirty();
            }
            Action::ToggleHistoryPanel => {
                let target = self.active_mut();
                target.history_panel_collapsed = !target.history_panel_collapsed;
                self.mark_geometry_dirty();
            }
            Action::ToggleFilesPanel => {
                let target = self.active_mut();
                target.files_panel_collapsed = !target.files_panel_collapsed;
                self.mark_geometry_dirty();
            }
            Action::SetTheme(theme) => {
                self.selected_theme = theme;
                self.apply_theme(cx);
                self.persist_setting(config::Setting::Theme(theme));
            }
            Action::SetRefreshMode(mode) => {
                self.set_refresh_mode(mode);
                self.persist_setting(config::Setting::Refresh(mode));
            }
            Action::ChangeSetting(setting) => self.change_setting(setting),
            Action::SetMainView(mode) => self.set_main_view(mode, cx),

            // ── Tabs ────────────────────────────────────────────────────
            Action::SelectTab(id) => self.activate_tab(id, cx),
            Action::SelectTabIndex(index) => {
                if let Some(tab) = self.tabs.get(index) {
                    let id = tab.id;
                    self.activate_tab(id, cx)
                }
            }
            Action::SelectNextTab => self.select_adjacent_tab(1, cx),
            Action::SelectPreviousTab => self.select_adjacent_tab(-1, cx),
            Action::SelectLastTab => self.select_last_tab(cx),
            Action::CloseTab(id) => self.close_tab(id, cx),
            Action::OpenClipboardPatch => self.open_clipboard_patch(cx),
            Action::CloseActiveTab => {
                if let Some(tab) = self.tabs.get(self.active) {
                    let id = tab.id;
                    self.close_tab(id, cx)
                }
            }
            Action::CloseOtherTabs(id) => self.close_other_tabs(id, cx),
            Action::MoveTab { id, to } => {
                self.move_tab(id, to);
            }

            // ── Clipboard ───────────────────────────────────────────────
            Action::Copy(text) => crate::write_clipboard(text, cx),
            Action::CopyDetail {
                revision,
                field,
                fallback,
            } => {
                // Author / committer / full description aren't kept in the
                // graph, so ask the actor for the revision's header and copy
                // from that, falling back to the in-memory value.
                let Some(tab) = self.active_tab_id() else {
                    return;
                };
                let Some(state) = self.tab_mut(tab) else {
                    return;
                };
                if !state.session.capabilities.details {
                    return crate::write_clipboard(fallback, cx);
                }
                let job = state.session.next_job();
                state.jobs.issue(job, Pending::DetailCopy(field, fallback));
                self.send(tab, diffui_core::Command::RevisionDetails { job, revision })
            }
            Action::CopyFileDiff => {
                if let Some(text) = current_file_diff_text(self) {
                    crate::write_clipboard(text, cx)
                }
            }
            Action::OpenUrl(url) => {
                open_url(&url);
            }
            Action::Bookmark(action) => self.update_bookmark(action, cx),
            Action::Forge(action) => self.update_forge(action, cx),
            Action::Revops(action) => self.perform_revops(action, cx),
            Action::Credential(action) => self.update_credential(action, cx),
            Action::CommandLine(action) => self.on_command_line_action(action, cx),
            Action::RebaseOntoTrunk(sources) => self.rebase_onto_trunk(sources),
            Action::Changes(message) => self.on_changes(message, cx),
            Action::Notes(message) => self.on_notes(message, cx),
            Action::History(action) => self.perform_history(action, cx),
            Action::RevealLogFile => {
                crate::logging::reveal_log_file();
            }
            Action::RevealConfigFile(file) => self.reveal_config_file(file),
            Action::Compare(action) => self.perform_compare(action),
            Action::Range(action) => self.perform_range(action, cx),
            Action::Review(action) => self.perform_review(action, cx),
            Action::ExpandFile(index) => self.expand_collapsed_file(index),
        }
    }

    /// Widget plumbing: positions, hovers, ticks, and the clicks whose meaning
    /// depends on state the widget can't see.
    pub(crate) fn on_select_row_key(&mut self, key: revision_list::RowSelectionKey, cx: &mut Cx) {
        self.close_revset_field();
        self.close_panel_peek();
        self.on_revision_row_click(key, cx);
    }

    pub(crate) fn on_sidebar_file_row(&mut self, display_index: usize) {
        let target = self.active_mut();
        let rows =
            diffui_core::file_tree_rows(&target.session.document.files, &target.collapsed_dirs);
        match rows.get(display_index) {
            Some(diffui_core::FileTreeRow::File { file_index, .. }) => {
                if *file_index < target.session.document.files.len() {
                    target.selected_file = *file_index;
                }
            }
            // `remove()` mutates, so it stays out of a match guard.
            #[allow(clippy::collapsible_match)]
            Some(diffui_core::FileTreeRow::Dir { path, .. }) => {
                if !target.collapsed_dirs.remove(path) {
                    target.collapsed_dirs.insert(path.clone());
                }
            }
            None => {}
        }
        // A pick closes a peeked tree; folding a folder keeps it.
        if matches!(
            rows.get(display_index),
            Some(diffui_core::FileTreeRow::File { .. })
        ) {
            self.close_panel_peek();
        }
    }

    pub(crate) fn on_changed_files_scrolled(&mut self, offset: f64) {
        self.active_mut().file_tree_scroll_offset = offset;
    }

    pub(crate) fn on_diff_scrolled(&mut self, offset: f32) {
        self.active_mut().diff_scroll_offset = offset;
    }

    pub(crate) fn on_source_scrolled(&mut self, offset: f32) {
        self.active_mut().source.scroll_offset = offset;
    }

    pub(crate) fn on_source_tree_scrolled(&mut self, offset: f64) {
        self.active_mut().source.tree_scroll_offset = offset;
    }

    pub(crate) fn on_set_hover(&mut self, target: Option<HoverTarget>) {
        self.hovered = target;
    }

    pub(crate) fn on_toast_dismiss(&mut self, id: u64) {
        self.toasts.retain(|toast| toast.id != id);
    }

    pub(crate) fn on_toast_tick(&mut self) {
        self.toasts
            .retain(|toast| toast.sticky || toast.born.elapsed() < TOAST_TTL);
    }

    pub(crate) fn on_open_toolbar_menu(
        &mut self,
        which: ToolbarMenu,
        anchor: Rectangle,
        cx: &mut Cx,
    ) {
        self.pop_mode(ModeKind::ActivityPopover);
        self.open_toolbar_menu(which, anchor, cx);
    }

    pub(crate) fn on_description_edited(&mut self, text: String) {
        if let Some(editor) = self.active_mut().description_editor_mut()
            && editor.saving_activity.is_none()
        {
            editor.content = text;
            editor.switch_blocked = false;
        }
    }

    pub(crate) fn on_activity_expand(&mut self, id: activity::ActivityId) {
        self.active_mut().activities.toggle_expand(id);
    }

    pub(crate) fn on_open_repo_listed(&mut self, listing: crate::path_browse::Listing) {
        if let Some(dialog) = self.open_repo_dialog_mut() {
            // A folder of the machine the prompt has since left.
            if dialog.host != listing.host {
                return;
            }
            if dialog.listing_pending.as_ref() == Some(&listing.dir) {
                dialog.listing_pending = None;
            }
            // A read for a folder the path has since left is
            // dropped, so the rows on screen stay up.
            let query = dialog.query();
            if let Some(query) = query.filter(|query| query.dir == listing.dir) {
                dialog.listing = Some(listing);
                dialog.listed_query = Some(query);
            }
        }
    }

    /// A drag on the history seam. Down to the minimum it collapses the pane;
    /// past it again, in the same drag, the pane comes back.
    pub(crate) fn on_sidebar_width_changed(&mut self, width: f32) {
        let collapsed = self.active().history_panel_collapsed;
        if width <= self.sidebar_min_width + f32::EPSILON {
            if !collapsed {
                self.active_mut().history_panel_collapsed = true;
                self.mark_geometry_dirty();
            }
            return;
        }
        if collapsed {
            self.active_mut().history_panel_collapsed = false;
            self.mark_geometry_dirty();
        }
        let files_width = self.files_pane_width();
        let files = if files_width > 0.0 {
            files_width + 1.0
        } else {
            0.0
        };
        let clamped = resize_handle::clamp_width_with_reserve(
            width,
            self.sidebar_min_width,
            self.window_size.width,
            files + 1.0 + resize_handle::MIN_DIFF_PANE_WIDTH,
        );
        if clamped != self.sidebar_width {
            self.sidebar_width = clamped;
            self.mark_geometry_dirty();
        }
    }

    pub(crate) fn on_changed_files_width_changed(&mut self, handle_x: f32) {
        let history_width = self.left_pane_width();
        let lead = if history_width > 0.0 {
            history_width + 1.0
        } else {
            0.0
        };
        let width = handle_x - lead;
        let collapsed = self.active().files_panel_collapsed;
        if width <= diff_panel::MIN_FILE_NAV_WIDTH + f32::EPSILON {
            if !collapsed {
                self.active_mut().files_panel_collapsed = true;
                self.mark_geometry_dirty();
            }
            return;
        }
        if collapsed {
            self.active_mut().files_panel_collapsed = false;
            self.mark_geometry_dirty();
        }
        let available = (self.window_size.width - lead - 1.0).max(diff_panel::MIN_FILE_NAV_WIDTH);
        let clamped = resize_handle::clamp_width(width, diff_panel::MIN_FILE_NAV_WIDTH, available);
        if clamped != self.file_nav_width {
            self.file_nav_width = clamped;
            self.mark_geometry_dirty();
        }
    }

    pub(crate) fn on_source_sidebar_row(&mut self, display_index: usize, cx: &mut Cx) {
        let (entries, rows) = self.source_entries_and_rows();
        match rows.get(display_index).cloned() {
            Some(diffui_core::SourceTreeRow::Dir { path, unlisted, .. }) => {
                if unlisted {
                    // Unenumerated ignored dir: expanding it is a
                    // lazy disk listing. Mark it expanded now so the
                    // arriving children render straight away.
                    let Some(tab) = self.active_tab_id() else {
                        return;
                    };
                    self.active_mut().source.expanded.insert(path.clone());
                    return self.list_ignored_dir(tab, path, cx);
                }
                let expanded = &mut self.active_mut().source.expanded;
                if !expanded.remove(&path) {
                    expanded.insert(path);
                }
            }
            Some(diffui_core::SourceTreeRow::File { entry_index, .. }) => {
                let path = entries.get(entry_index).map(|entry| entry.path.clone());
                if let Some(path) = path {
                    self.select_source_file(path);
                }
            }
            None => {}
        }
    }

    pub(crate) fn on_source_filter_changed(&mut self, query: String) {
        self.active_mut().source.filter = query;
        // New result set — jump the list back to the top. The code
        // pane's restore re-applies its own live offset, so only the
        // sidebar actually moves.
        self.active_mut().source.tree_scroll_offset = 0.0;
        self.scroll_restore_token = self.scroll_restore_token.wrapping_add(1);
    }

    pub(crate) fn on_source_filter_submit(&mut self) {
        // Open the best match (the ranked list's first row). A no-op
        // when the box is empty — the first tree row is a directory.
        let (entries, rows) = self.source_entries_and_rows();
        if let Some(diffui_core::SourceTreeRow::File { entry_index, .. }) = rows.first()
            && let Some(path) = entries.get(*entry_index).map(|entry| entry.path.clone())
        {
            self.select_source_file(path);
        }
    }

    pub(crate) fn on_browse_file_from_diff(&mut self, file_index: usize) {
        let target = self.active();
        let Some(file) = target.session.document.files.get(file_index) else {
            return;
        };
        let revision = target.session.selected_revision.clone();
        let path = file.path.clone();
        self.open_source_browser(revision, Some(path));
    }

    pub(crate) fn on_revision_drag_start(&mut self, row: usize, cx: &mut Cx) {
        // A ghost or landed row drags the commit it stands for.
        let Some(index) = self.active().origin_row(row) else {
            return;
        };
        self.on_drag_start(index, cx);
    }

    pub(crate) fn on_revision_drag_hover(
        &mut self,
        spot: Option<revision_list::DropSpot>,
        cx: &mut Cx,
    ) {
        // Over a preview-only row (a ghost, where the moved commits
        // land), the spot stays where it was: the preview put those
        // rows under the cursor, they aren't somewhere new to aim.
        let spot = match spot {
            Some(spot) => match self.active().loaded_spot(spot) {
                Some(spot) => Some(spot),
                None => return,
            },
            None => None,
        };
        let Some(draft) = self.active_mut().op_draft_mut() else {
            return;
        };
        if draft.hover_spot == spot {
            return;
        }
        draft.hover_spot = spot;
        draft.draft.candidate = match spot {
            Some(revision_list::DropSpot::OnRow(index)) => Some(index),
            _ => None,
        };
        self.kick_draft_preview(cx);
    }

    pub(crate) fn on_revision_drag_drop(&mut self, spot: Option<revision_list::DropSpot>) {
        // Released over a preview-only row: drop where the preview
        // shows it landing.
        let spot = spot.and_then(|spot| {
            self.active()
                .loaded_spot(spot)
                .or_else(|| self.active().op_draft().and_then(|draft| draft.hover_spot))
        });
        self.on_drag_drop(spot);
    }

    pub(crate) fn on_draft_hover_candidate(&mut self, index: Option<usize>, cx: &mut Cx) {
        // Mouse-hover targeting: arm the hovered row as the candidate,
        // exactly like j/k. Leaving the rows (`None`) keeps the last
        // candidate armed — same persistence the keyboard gets.
        let Some(index) = index.and_then(|row| self.active().target_row(row)) else {
            return;
        };
        let target = self.active_mut();
        let commits = target.session.commits.len();
        let Some(draft) = target.op_draft_mut() else {
            return;
        };
        if draft.draft.candidate == Some(index) || index >= commits {
            return;
        }
        draft.draft.candidate = Some(index);
        self.kick_draft_preview(cx);
    }

    pub(crate) fn on_file_highlighted(
        &mut self,
        document_id: u64,
        file_index: usize,
        spans: Vec<(usize, usize, Vec<SyntaxSpan>)>,
    ) {
        let Some((_, target)) = self.document_target_mut(document_id) else {
            // The document was replaced; this result highlighted a
            // dead snapshot.
            return;
        };
        let session = &mut target.session;
        session.highlight_in_flight = session.highlight_in_flight.saturating_sub(1);
        let mut applied = false;
        if let Some(file) = session.document.files.get_mut(file_index) {
            for (hunk_index, line_index, line_spans) in spans {
                if let Some(line) = file
                    .hunks
                    .get_mut(hunk_index)
                    .and_then(|hunk| hunk.lines.get_mut(line_index))
                {
                    line.syntax = line_spans;
                    applied = true;
                }
            }
        }
        // Re-shape this file's rows, now carrying spans. The text and layout
        // are untouched, so every other cache survives.
        if applied {
            if target.paint_stamps.len() <= file_index {
                target.paint_stamps.resize(file_index + 1, 0);
            }
            target.paint_stamps[file_index] = target.paint_stamps[file_index].wrapping_add(1);
        }
        self.spawn_highlights(document_id);
    }

    /// The platform half: window geometry and lifecycle, modifiers, the OS
    /// appearance, and the raw key presses the keymap resolves.
    pub(crate) fn on_window_focus_changed(&mut self, focused: bool) {
        let gained_focus = focused && !self.app_focused;
        let lost_focus = !focused && self.app_focused;
        self.app_focused = focused;

        // Flush pending geometry immediately on focus loss. App-switch and quit
        // almost always blur the window first, so this closes the gap between a
        // resize and the debounce timer firing.
        if lost_focus && self.geometry_dirty_since.is_some() {
            self.geometry_dirty_since = None;
            self.current_window_state().save();
        }

        if gained_focus && let Some(tab) = self.active_tab_id() {
            self.start_repository_snapshot(tab, RefreshOrigin::Focus);
        }
    }

    /// Re-clamps the panes to the window, with the split unmarked: the saved
    /// width was clamped against the *saved* window size. Opening onto a smaller
    /// screen (an external display unplugged since the last run) gives a narrower
    /// window, and without this the split stays where it was and the diff pane
    /// opens below its minimum.
    pub(crate) fn clamp_panes_to_window(&mut self) {
        let width = self.window_size.width;
        let files_width = self.files_pane_width();
        self.sidebar_width = resize_handle::clamp_width_with_reserve(
            self.sidebar_width,
            self.sidebar_min_width,
            width,
            if files_width > 0.0 {
                files_width + 1.0
            } else {
                0.0
            } + 1.0
                + resize_handle::MIN_DIFF_PANE_WIDTH,
        );
        let history_width = self.left_pane_width();
        let lead = if history_width > 0.0 {
            history_width + 1.0
        } else {
            0.0
        };
        self.file_nav_width = resize_handle::clamp_width(
            self.file_nav_width,
            diff_panel::MIN_FILE_NAV_WIDTH,
            (width - lead - 1.0).max(diff_panel::MIN_FILE_NAV_WIDTH),
        );
    }

    /// The window opened: seed tracking from the real window without marking
    /// dirty, since the geometry we'd persist already matches what's on disk.
    pub(crate) fn on_window_opened(&mut self, position: Option<Point>, size: Size) {
        crate::app_menu::install(self);
        self.window_size = size;
        if self.window_mode == window_state::WindowMode::Windowed {
            self.restored_window_size = size;
            if position.is_some() {
                self.window_position = position;
            }
        }
        self.clamp_panes_to_window();
    }

    pub(crate) fn on_window_bounds_changed(
        &mut self,
        size: Size,
        window_bounds: gpui_kit::WindowBounds,
        display: Option<String>,
    ) {
        let mut dirty = false;
        if self.window_size != size {
            self.window_size = size;
            // Shrinking the window can push the split past the diff pane's
            // minimum, so re-clamp rather than persist a width the new size
            // can't show.
            self.clamp_panes_to_window();
            dirty = true;
        }
        let (mode, restore) = match window_bounds {
            gpui_kit::WindowBounds::Windowed(bounds) => {
                (window_state::WindowMode::Windowed, bounds)
            }
            gpui_kit::WindowBounds::Maximized(bounds) => {
                (window_state::WindowMode::Maximized, bounds)
            }
            gpui_kit::WindowBounds::Fullscreen(bounds) => {
                (window_state::WindowMode::Fullscreen, bounds)
            }
        };
        if self.window_mode != mode {
            self.window_mode = mode;
            dirty = true;
        }
        let restore_size: Size = restore.size.into();
        let restore_pos: Point = restore.origin.into();
        if restore_size.width.is_finite()
            && restore_size.height.is_finite()
            && restore_size.width >= 100.0
            && restore_size.height >= 100.0
        {
            if self.restored_window_size != restore_size {
                self.restored_window_size = restore_size;
                dirty = true;
            }
            if self.window_position != Some(restore_pos) || self.window_display != display {
                self.window_position = Some(restore_pos);
                self.window_display = display;
                dirty = true;
            }
        } else if self.window_display != display {
            self.window_display = display;
            dirty = true;
        }
        if dirty {
            self.mark_geometry_dirty();
        }
    }

    /// Debounce tick: only write once the changes have settled. A drag keeps
    /// bumping `geometry_dirty_since`, so the elapsed check holds the write back
    /// until the burst stops.
    pub(crate) fn on_window_persist_state(&mut self) {
        if let Some(since) = self.geometry_dirty_since
            && since.elapsed() >= WINDOW_STATE_DEBOUNCE
        {
            self.geometry_dirty_since = None;
            self.current_window_state().save();
        }
    }

    /// The window is closing or the app quitting. ⌘Q and the close button raise
    /// no focus loss, so without this the last resize, tab or revset is lost.
    pub(crate) fn on_window_close_requested(&mut self) {
        self.geometry_dirty_since = None;
        self.current_window_state().save();
    }

    /// Resolve a key press through the keymap and run whatever it names.
    ///
    /// `consumed` says a text input has the keyboard. The revset box is an inline
    /// text input with no mode of its own, so without that check its typing would
    /// also drive file navigation.
    ///
    /// Returns whether the key was taken. A taken key stops there, which is what
    /// lets the app see Esc before a focused input does.
    pub(crate) fn on_key_pressed(
        &mut self,
        key: &keyboard::Key,
        modifiers: keyboard::Modifiers,
        consumed: bool,
        cx: &mut Cx,
    ) -> bool {
        if matches!(key, keyboard::Key::Named(keyboard::Named::Escape)) {
            self.cancel_tab_drag(cx);
        }
        let Some(chord) = Chord::from_event(key, modifiers) else {
            return false;
        };
        let context = self.key_context();
        // A peeked panel is the topmost thing on screen until a mode opens over it.
        if context == Context::Base
            && self.panel_peek.is_some()
            && matches!(key, keyboard::Key::Named(keyboard::Named::Escape))
        {
            self.close_panel_peek();
            return true;
        }
        if context == Context::Base
            && self
                .revset_field_key(key, modifiers, consumed, cx)
                .is_some()
        {
            return true;
        }
        let Some(id) = self.resolve_chord(context, &chord, consumed) else {
            return false;
        };
        // A key a focused field also edits with (Backspace) stays the field's
        // when the command bound to it has nothing to do right now.
        if consumed
            && self
                .registry
                .get(&id)
                .is_some_and(|command| command.build(self, CommandArg::None).is_none())
        {
            return false;
        }
        self.run_command(&id, CommandArg::None, cx);
        true
    }

    /// The command a chord names in `context`, falling back to the base context
    /// only where the mode allows it (see [`crate::modes::passes_through`]).
    pub(crate) fn resolve_chord(
        &self,
        context: Context,
        chord: &Chord,
        consumed: bool,
    ) -> Option<commands::CommandId> {
        let claim = |context: Context| {
            if consumed && modes::needs_unconsumed(context, chord) {
                return None;
            }
            self.keymap.resolve(context, chord)
        };
        claim(context).or_else(|| {
            modes::passes_through(context, chord)
                .then(|| claim(Context::Base))
                .flatten()
        })
    }

    pub(crate) fn palette_on_query_changed(&mut self, query: String, cx: &mut Cx) {
        // Take the palette out of `self` so the matcher can borrow
        // `&self` (commits / files / recents) directly. Previously
        // this cloned the entire app per keystroke; on a 40k-commit
        // repo that deep clone was the bulk of the typing latency.
        let Some(mut state) = self.take_palette() else {
            return;
        };
        let depth = state.stack.len().saturating_sub(1);
        if let Some(column) = state.top_mut() {
            let old = std::mem::replace(&mut column.query, query);
            if depth == 0
                && let Some(settle) = self.command_line_edited(column, &old, cx)
            {
                column.matches.clear();
                column.dirty = false;
                self.push_mode(Mode::Palette(state));
                return settle;
            }
            column.dirty = true;
            // Editing resets `:` commit-search back to its "press ⏎"
            // prompt (the prior results are for a stale query).
            column.searched = false;
            if let Some(job) = column.history.take() {
                self.cancel_history_search(job);
            }
            column.query_version = column.query_version.wrapping_add(1);
            // Debounce: the matcher scans every commit, so coalesce
            // fast typing rather than re-matching on each keystroke.
            self.palette_query
                .arm(PALETTE_QUERY_DEBOUNCE, cx, move |this, _| {
                    this.palette_on_recompute(depth);
                });
        }
        self.push_mode(Mode::Palette(state));
    }

    /// Re-run the matcher for column `depth`, unless something else already
    /// did since its query last changed.
    pub(crate) fn palette_on_recompute(&mut self, depth: usize) {
        let Some(mut state) = self.take_palette() else {
            return;
        };
        if let Some(column) = state.stack.get_mut(depth)
            && column.dirty
        {
            column.selected = 0;
            column.dirty = false;
            palette::recompute_matches(column, self, false);
        }
        self.push_mode(Mode::Palette(state));
    }

    pub(crate) fn palette_on_select_index(&mut self, depth: usize, index: usize) {
        if self.command_line().is_some() {
            self.command_line_select(index);
            return;
        }
        if let Some(state) = self.palette_mut()
            && state.stack.len() == depth + 1
            && let Some(column) = state.stack.get_mut(depth)
            && index < column.matches.len()
        {
            column.selected = index;
        }
    }

    pub(crate) fn palette_on_accept_index(&mut self, depth: usize, index: usize, cx: &mut Cx) {
        if self.command_line().is_some() {
            self.command_line_accept_index(index, cx);
            return;
        }
        // The click carries the column it was drawn in: a push or pop
        // between the press and its delivery must not run whatever row
        // now sits at that index in a different column.
        let addressed = self
            .palette_mut()
            .is_some_and(|state| state.stack.len() == depth + 1);
        if !addressed {
            return;
        }
        if let Some(state) = self.palette_mut()
            && let Some(column) = state.stack.get_mut(depth)
            && index < column.matches.len()
        {
            column.selected = index;
        }
        self.palette_accept_current(cx)
    }

    pub(crate) fn find_on_query_changed(&mut self, query: String, cx: &mut Cx) {
        if let Some(state) = self.active_mut().find_mut() {
            state.query = query;
            state.error = None;
            let Some(tab) = self.active_tab_id() else {
                return;
            };
            self.active_mut()
                .find_debounce
                .arm(find::DEBOUNCE, cx, move |this, _| {
                    if this.is_active(tab) {
                        this.find_on_recompute();
                    }
                });
        }
    }

    pub(crate) fn find_on_recompute(&mut self) {
        let target = self.active_mut();
        if let Some(state) = target.find() {
            let (matches, error) = find::compute_matches(state, target.find_files());
            if let Some(state) = self.active_mut().find_mut() {
                state.matches = matches;
                state.error = error;
                state.active = if state.matches.is_empty() {
                    None
                } else {
                    Some(0)
                };
                state.scroll_token = state.scroll_token.wrapping_add(1);
            }
        }
    }

    pub(crate) fn find_on_toggle_case(&mut self) {
        if let Some(state) = self.active_mut().find_mut() {
            state.case_sensitive = !state.case_sensitive;
            self.refind_now();
        }
    }

    pub(crate) fn find_on_toggle_regex(&mut self) {
        if let Some(state) = self.active_mut().find_mut() {
            state.regex = !state.regex;
            self.refind_now();
        }
    }

    pub(crate) fn menu_on_hover(&mut self, path: Vec<usize>) {
        // Hover is `on_enter`-driven (geometry-free, can't mis-hit). On
        // the open branch (or with no flyout open) it commits at once.
        // An off-branch row while a flyout is open is held as *pending*
        // only when the pointer is actually sweeping — a slow crawl onto
        // a row is aim, not transit, and commits directly. A pending row
        // commits once the cursor veers out of the trajectory wedge
        // (MenuMouseMoved) or the sweep stalls (MenuTick).
        let Some(m) = self.menu_mut() else {
            return;
        };
        m.entered = true;
        if m.open_path.is_empty() || m.on_open_branch(&path) || m.moving_slowly() {
            m.activate(path);
        } else {
            m.pending_row = Some(path);
        }
    }

    pub(crate) fn menu_on_mouse_moved(&mut self, pos: Point) {
        if self.menu().is_none() {
            return;
        }
        // Off-branch sweep pending: commit the row the moment the cursor
        // leaves the triangle aimed at the flyout (a veer). The apex
        // itself is eased toward the cursor on the menu tick (see
        // `MenuTick`), frozen while a row is pending — so it sits upstream
        // and the wedge has room during a sweep. No distance ceiling: a
        // big menu can take as long as the sweep keeps moving (stalls are
        // the tick's job). A not-yet-set apex (submenu only just opened)
        // holds the row pending rather than stealing it.
        let commit = {
            let m = self.menu().expect("just checked");
            m.pending_row
                .as_ref()
                .map(|_| match (m.flyout_origin, menu::flyout_rect(self, m)) {
                    (Some(apex), Some(fly)) => !menu::heading_to_flyout(apex, pos, fly),
                    _ => false,
                })
        };
        let m = self.menu_mut().expect("just checked");
        m.note_cursor_move(pos);
        if commit == Some(true)
            && let Some(path) = m.pending_row.take()
        {
            m.activate(path);
        }
    }

    pub(crate) fn menu_on_select(
        &mut self,
        path: Vec<usize>,
        button: gpui_kit::MouseButton,
        cx: &mut Cx,
    ) {
        let Some(open) = self.menu_mut() else {
            return;
        };
        // The opening press's own release picks nothing if the pointer stayed
        // put: the menu may have landed under a cursor that only asked to see
        // it. Once the pointer has dragged onto a row while holding the opening
        // button (or on any later click), releasing over a leaf picks it.
        // Only a leaf picks; a release on a submenu/disabled/separator row
        // leaves the (already hover-opened) menu as it is.
        let pick = !open.opening_release(button) || open.dragged;
        if pick && let Some(menu::MenuEntry::Item { command, arg, .. }) = open.entry_at(&path) {
            let (command, arg) = (command.clone(), arg.clone());
            self.pop_mode(ModeKind::Menu);
            self.run_command(&command, arg, cx);
        }
    }

    pub(crate) fn menu_on_card_scrolled(&mut self, depth: usize, offset: f32) {
        if let Some(m) = self.menu_mut() {
            if m.scrolls.len() <= depth {
                m.scrolls.resize(depth + 1, 0.0);
            }
            m.scrolls[depth] = offset;
        }
    }

    pub(crate) fn menu_on_dismiss(&mut self) {
        self.pop_mode(ModeKind::Menu);
    }

    pub(crate) fn menu_on_scrim_release(&mut self, button: gpui_kit::MouseButton) {
        if let Some(menu) = self.menu_mut() {
            // Same gate the row `Select` uses, on the other half of the
            // window: the opening press's release lands here when the
            // cursor sits outside the cards — swallow it and keep the
            // menu open. A later release — or one after the cursor has
            // dragged into the menu — dismisses.
            if !menu.opening_release(button) || menu.entered {
                self.pop_mode(ModeKind::Menu);
            }
        }
    }

    // Drives three time-based effects while a menu is open: the
    // right-click glow pulse (re-running `view`), easing the trajectory
    // apex toward the cursor, and the sweep-stall commit. Easing on this
    // fixed clock — not on raw moves — is what makes the apex lag by a
    // velocity-proportional amount during a sweep yet catch up when the
    // cursor idles. Frozen while a row is pending so the wedge keeps a
    // stable upstream origin mid-sweep.
    pub(crate) fn menu_on_tick(&mut self) {
        if let Some(m) = self.menu_mut() {
            if m.pending_row.is_none() {
                if let Some(cursor) = m.cursor {
                    m.flyout_origin = Some(menu::ease_apex(m.flyout_origin, cursor));
                }
            } else if m.sweep_stalled()
                && let Some(path) = m.pending_row.take()
            {
                // The wedge only protects an *ongoing* sweep. Idle or
                // crawling for a beat means the user settled on the row
                // they're over — the hold ends and that row wins, instead
                // of the guard pinning the old flyout open forever.
                m.activate(path);
            }
        }
    }

    /// Open the palette. It shares one keyboard with the find bar and the
    /// open-repo dialog, so those close rather than sit behind the modal.
    /// Ask a declared command's `choose` prompt in the palette.
    pub(crate) fn open_choices(
        &mut self,
        run: crate::user_commands::RunId,
        title: &str,
        choices: Vec<String>,
        cx: &mut Cx,
    ) {
        self.active_mut().pop_mode(ModeKind::Find);
        self.pop_mode(ModeKind::OpenRepo);
        self.pop_mode(ModeKind::TabList);
        self.pop_mode(ModeKind::Palette);
        let state = PaletteState::choose(self, run, title.to_owned(), choices);
        self.push_mode(Mode::Palette(state));
        crate::input::focus(palette::PALETTE_INPUT_ID, cx)
    }

    fn open_palette(&mut self, cx: &mut Cx) {
        self.open_palette_with(String::new(), cx)
    }

    fn open_palette_with(&mut self, query: String, cx: &mut Cx) {
        self.active_mut().pop_mode(ModeKind::Find);
        self.pop_mode(ModeKind::OpenRepo);
        self.pop_mode(ModeKind::TabList);
        self.pop_mode(ModeKind::Palette);
        let caret = query.len();
        let state = PaletteState::open_with(self, query);
        self.push_mode(Mode::Palette(state));
        crate::input::focus(palette::PALETTE_INPUT_ID, cx);
        if caret > 0 {
            crate::input::set_caret(palette::PALETTE_INPUT_ID, caret, cx);
        }
    }

    /// Lift the palette out of the mode stack so the matcher can borrow `&self`
    /// — the commits, files and recents it ranks against. The caller must push
    /// it back.
    pub(crate) fn take_palette(&mut self) -> Option<PaletteState> {
        match self.pop_mode(ModeKind::Palette) {
            Some(Mode::Palette(state)) => Some(state),
            _ => None,
        }
    }

    /// Move the palette's highlighted row, scrolling it back into view when the
    /// move pushed it out.
    fn palette_move(&mut self, delta: i32, cx: &mut Cx) {
        if self.command_line_move(delta, cx).is_some() {
            return;
        }
        let Some(state) = self.palette_mut() else {
            return;
        };
        let Some(column) = state.top_mut() else {
            return;
        };
        if column.matches.is_empty() {
            return;
        }
        let len = column.matches.len() as i32;
        // The view scrolls the highlight into sight.
        column.selected = (column.selected as i32 + delta).rem_euclid(len) as usize;
    }

    /// Open the find bar, closing the overlays that share its keyboard.
    fn open_find(&mut self, cx: &mut Cx) {
        self.pop_mode(ModeKind::Palette);
        self.pop_mode(ModeKind::OpenRepo);
        if self.active().find().is_none() {
            self.active_mut()
                .push_mode(TabMode::Find(FindState::default()));
        }
        crate::input::focus(find::FIND_INPUT_ID, cx)
    }

    /// Browse `selection`: the plain-click / palette-jump path.
    pub(crate) fn select_revision(&mut self, selection: RevisionSelection) {
        let target = self.active_mut();
        target.revision_multi_selection.clear();
        if target.session.selected_revision != selection {
            if let Some(editor) = target.description_editor_mut()
                && editor.is_dirty()
            {
                editor.switch_blocked = true;
                return;
            }
            target.pop_mode(ModeKind::Description);
        }
        // A fixed range or a span says nothing about the clicked revision,
        // so a click leaves it even on the row already selected.
        let leaves_range = crate::range::browsing_leaves(&target.session);
        if target.session.selected_revision == selection && !leaves_range {
            // The selected row remains stable; files live in the review pane.
        } else if target.session.diff_pending() == Some(&selection) && !leaves_range {
            // Already loading this revision — let it land.
        } else if let Some(tab) = self.active_tab_id() {
            let effects = self.active_mut().session.browse(selection);
            self.run_effects(tab, effects);
        }
    }

    /// A click on a revision row. What it means depends on the modifiers held
    /// and on whether a draft is picking a destination, neither of which the
    /// widget can see — so the row publishes the click and this resolves it.
    fn on_revision_row_click(&mut self, key: revision_list::RowSelectionKey, cx: &mut Cx) {
        let selection = selection_from_key(&key);
        // Target mode: a plain click *arms* the row as the destination
        // candidate (same as hover / j-k); the Apply button, ↵, or a
        // drop executes. One-click execution was too easy to fire by
        // accident once hover started arming rows. ⌘-click toggles the
        // row as a draft *source* and stays in the mode — stack extra
        // merge parents / revisions to rebase / squash sources, or
        // un-stack them.
        if self.active().op_draft().is_some() {
            if self.modifiers.command() {
                return self.draft_toggle_source(selection, cx);
            }
            let index = match &selection {
                RevisionSelection::WorkingCopy => {
                    self.active().session.commits.working_copy_index()
                }
                RevisionSelection::Commit(id) => self
                    .active()
                    .session
                    .commits
                    .iter()
                    .position(|row| row.commit_id() == id),
            };
            let Some(index) = index else {
                return;
            };
            let Some(draft) = self.active_mut().op_draft_mut() else {
                return;
            };
            if draft.draft.candidate == Some(index) {
                return;
            }
            draft.draft.candidate = Some(index);
            draft.hover_spot = None;
            return self.kick_draft_preview(cx);
        }
        // Outside target mode, ⌘-click marks/unmarks the row for a
        // batch action and ⇧-click marks the visible range between
        // the browsed row and the clicked one. Neither navigates —
        // the marked set is a separate axis from the browsed
        // revision, consumed by the context menu's batch items.
        // jj-gated like every mutation entry point.
        if (self.modifiers.command() || self.modifiers.shift())
            && self.active().session.capabilities.mutate
        {
            let commit_id = match &selection {
                RevisionSelection::WorkingCopy => self
                    .active()
                    .session
                    .commits
                    .working_copy()
                    .map(|row| row.commit_id().to_owned()),
                RevisionSelection::Commit(id) => Some(id.clone()),
            };
            let Some(commit_id) = commit_id else {
                return;
            };
            if self.modifiers.shift() {
                let clicked = self
                    .active()
                    .session
                    .commits
                    .iter()
                    .position(|row| row.commit_id() == commit_id);
                // Anchor on the browsed row, Finder-style; replaces
                // any previous marks.
                if let (Some(clicked), Some(anchor)) =
                    (clicked, self.active().session.selected_commit_index)
                {
                    let (lo, hi) = (clicked.min(anchor), clicked.max(anchor));
                    self.active_mut().revision_multi_selection = (lo..=hi)
                        .map(|index| {
                            self.active()
                                .session
                                .commits
                                .row(index)
                                .commit_id()
                                .to_owned()
                        })
                        .collect();
                    // The span shows as one diff, `jj diff -r` over it.
                    return self.sync_span(true);
                }
                // No anchor to span from — fall through to a toggle.
            }
            if let Some(found) = self
                .active()
                .revision_multi_selection
                .iter()
                .position(|id| *id == commit_id)
            {
                self.active_mut().revision_multi_selection.remove(found);
            } else {
                self.active_mut().revision_multi_selection.push(commit_id);
            }
            return self.sync_span(false);
        }
        self.select_revision(selection)
    }

    /// Right-click on a revision row: retarget the marks if needed, then pop
    /// the context menu.
    pub(crate) fn open_revision_menu(
        &mut self,
        key: revision_list::RowSelectionKey,
        row_rect: Rectangle,
        cursor: Point,
        cx: &mut Cx,
    ) {
        // Right-clicking during target mode reads as "do something
        // else instead" — drop the draft rather than nesting modes.
        self.active_mut().pop_mode(ModeKind::Draft);
        let Some(repository) = self.active().repository.clone() else {
            return;
        };
        // jj-only for now — the mutations are jj-lib transactions.
        if !matches!(repository.vcs, Vcs::Jj) {
            return;
        }
        // Right-click inside the marked set keeps it (the menu shows
        // the batch actions); outside it re-targets the clicked row
        // alone, Finder-style.
        if !self.active().revision_multi_selection.is_empty() {
            let clicked_id = match &key {
                revision_list::RowSelectionKey::WorkingCopy => self
                    .active()
                    .session
                    .commits
                    .working_copy()
                    .map(|row| row.commit_id().to_owned()),
                revision_list::RowSelectionKey::Commit(id) => Some(id.clone()),
            };
            let inside =
                clicked_id.is_some_and(|id| self.active().revision_multi_selection.contains(&id));
            if !inside {
                self.active_mut().revision_multi_selection.clear();
            }
        }
        // macOS pops the native menu (blocking) with a pulsing glow over
        // `row_rect`; every other platform opens the overlay at the
        // cursor. Either way the chosen command dispatches the same way.
        self.open_revision_context_menu(repository, selection_from_key(&key), row_rect, cursor, cx)
    }

    /// Left-press on the commit header's "more" button: drop the revision
    /// context menu below the button.
    pub(crate) fn open_revision_menu_below(
        &mut self,
        key: revision_list::RowSelectionKey,
        anchor: Rectangle,
        cx: &mut Cx,
    ) {
        self.active_mut().pop_mode(ModeKind::Draft);
        let Some(repository) = self.active().repository.clone() else {
            return;
        };
        if !matches!(repository.vcs, Vcs::Jj) {
            return;
        }
        self.open_revision_context_menu_below(repository, selection_from_key(&key), anchor, cx)
    }

    /// Turn the selected revision's description strip into its inline editor.
    pub(crate) fn open_description_editor(&mut self, cx: &mut Cx) {
        let target = self.active_mut();
        if target
            .description_editor()
            .is_some_and(|editor| editor.target == target.session.selected_revision)
        {
            crate::input::focus(diff_panel::DESCRIPTION_EDITOR_ID, cx);
            return;
        }
        if !target.session.capabilities.mutate {
            return;
        }
        let Some(description) = target
            .session
            .revision_details
            .as_ref()
            .map(|details| details.description.clone())
        else {
            return;
        };
        // The editor occupies the description's slot in the scrollable
        // revision header. Reveal it before focusing when editing was
        // triggered from farther down a diff.
        target.diff_scroll_offset = 0.0;
        target.pop_mode(ModeKind::Find);
        let editor = DescriptionEditor {
            target: target.session.selected_revision.clone(),
            original: description.clone(),
            content: description.clone(),
            saving_activity: None,
            switch_blocked: false,
            commit: false,
            wc_change: target
                .session
                .commits
                .working_copy()
                .map(|row| row.change_id().to_owned()),
            generating: None,
        };
        target.push_mode(TabMode::Description(editor));
        self.scroll_restore_token = self.scroll_restore_token.wrapping_add(1);
        crate::input::focus(diff_panel::DESCRIPTION_EDITOR_ID, cx)
    }

    /// Open the description editor on `target`, browsing to it first when it
    /// isn't the revision on screen.
    fn edit_description(&mut self, target: RevisionSelection, cx: &mut Cx) {
        self.active_mut().pending_commit = false;
        if self.active().session.selected_revision == target {
            return self.open_description_editor(cx);
        }
        if let Some(editor) = self.active_mut().description_editor_mut()
            && (editor.is_dirty() || editor.saving_activity.is_some())
        {
            editor.switch_blocked = true;
            return;
        }
        self.active_mut().pending_description_edit = Some(target.clone());
        self.select_revision(target)
    }

    fn save_description(&mut self) {
        let Some(tab_id) = self.active_tab_id() else {
            return;
        };
        let Some(editor) = self.active().description_editor() else {
            return;
        };
        // A commit may keep the description as it stands.
        if editor.saving_activity.is_some() || !(editor.is_dirty() || editor.commit) {
            return;
        }
        let shown_wc = self
            .active()
            .session
            .commits
            .working_copy()
            .map(|row| row.change_id());
        if (editor.commit || editor.target == RevisionSelection::WorkingCopy)
            && editor.wc_change.as_deref() != shown_wc
        {
            return self.push_error_toast(
                "Description not saved",
                "The working copy moved. Check the selection and try again.",
            );
        }
        let (op, label) = crate::revops::description_save_op(editor);
        let (activity_id, _) = self.begin_activity(tab_id, label, false);
        if let Some(editor) = self.active_mut().description_editor_mut() {
            editor.saving_activity = Some(activity_id);
            editor.switch_blocked = false;
        }
        self.run_mutation(PendingMutation {
            op,
            tab_id,
            activity_id,
            allow_immutable: false,
        })
    }

    /// Enter target mode with `source` as the draft's first source — or, for
    /// a [`mutations::DraftKind::New`] draft (which has no sources), with
    /// `source` armed as the destination.
    pub(crate) fn start_draft(
        &mut self,
        kind: mutations::DraftKind,
        source: RevisionSelection,
        cx: &mut Cx,
    ) {
        if kind == mutations::DraftKind::New {
            return self.start_draft_with(
                kind,
                Vec::new(),
                Some((source, mutations::PlacementKind::Onto)),
                cx,
            );
        }
        self.start_draft_with(kind, vec![source], None, cx)
    }

    /// Arm a placement on the active draft, re-previewing the result.
    fn set_draft_placement(&mut self, placement: mutations::PlacementKind, cx: &mut Cx) {
        if let Some(draft) = self.active_mut().op_draft_mut() {
            draft.draft.placement = placement;
            draft.hover_spot = None;
        }
        self.kick_draft_preview(cx)
    }

    /// Walk the destination candidate `delta` rows, skipping draft sources.
    fn move_draft_candidate(&mut self, delta: i32, cx: &mut Cx) {
        let target = self.active();
        let len = target.session.commits.len();
        let Some(draft) = target.op_draft() else {
            return;
        };
        if len == 0 {
            return;
        }
        // Walk from the current candidate in `delta`'s direction to
        // the next non-source row. The first move anchors on the
        // *draft source's* row (the revision being moved) — a
        // context-menu draft can start on a row that isn't the
        // selection, and starting from the stale selection made the
        // first j/k land somewhere unrelated. One O(n) scan, only on
        // a draft's first nav.
        let session = &target.session;
        let start = draft
            .draft
            .candidate
            .or_else(|| {
                session
                    .commits
                    .iter()
                    .position(|row| draft.draft.is_source(row.commit_id()))
            })
            .or(session.selected_commit_index)
            .map(|index| index as i64 + delta as i64)
            .unwrap_or(if delta >= 0 { 0 } else { len as i64 - 1 });
        let step = if delta >= 0 { 1 } else { -1 };
        let mut next = start;
        let found = loop {
            if next < 0 || next >= len as i64 {
                break None;
            }
            let row = session.commits.row(next as usize);
            if draft.draft.target_valid(row.commit_id()) {
                break Some(next as usize);
            }
            next += step;
        };
        let Some(found) = found else {
            return;
        };
        if let Some(draft) = self.active_mut().op_draft_mut() {
            draft.draft.candidate = Some(found);
            draft.hover_spot = None;
        }
        let tab = self.active_mut();
        tab.candidate_reveal_token = tab.candidate_reveal_token.wrapping_add(1);
        self.kick_draft_preview(cx)
    }

    /// A drag crossed the activation threshold on a commit row.
    fn on_drag_start(&mut self, index: usize, cx: &mut Cx) {
        // A drag that activates right after a confirm-on-press (the
        // press ran the draft, the move crossed the threshold) must
        // not spawn a phantom draft on the mutation's target.
        if self.mutation_busy() {
            return;
        }
        // Dragging a row that's already a source of the active draft
        // *continues* that draft — kind, mode, and stacked sources
        // intact. Without this, starting "Whole branch onto…" (or a
        // squash/merge) and then dragging the row to its target
        // silently downgraded the draft to a plain single-revision
        // rebase, so the panel never previewed the resolved branch.
        let target = self.active();
        if let Some(draft) = target.op_draft()
            && index < target.session.commits.len()
            && draft
                .draft
                .is_source(target.session.commits.row(index).commit_id())
        {
            return;
        }
        // A marked row drags the whole marked set; an unmarked one drags
        // itself. `start_draft_with` filters rows that left the graph and
        // clears the marks once the draft's source wash takes over.
        let sources = crate::revops::drag_sources(self, index);
        if sources.is_empty() {
            return;
        }
        // ⌥ at drag start opts into moving the whole subtree.
        let mode = if self.modifiers.alt() {
            mutations::RebaseSourceMode::WithDescendants
        } else {
            mutations::RebaseSourceMode::Revisions
        };
        self.start_draft_with(mutations::DraftKind::Rebase { mode }, sources, None, cx)
    }

    /// A drag released: execute the draft on the spot, or keep target mode.
    fn on_drag_drop(&mut self, spot: Option<revision_list::DropSpot>) {
        let Some(spot) = spot else {
            // Released outside any spot: stay in target mode so the
            // op bar keeps offering click / keyboard picking.
            if let Some(draft) = self.active_mut().op_draft_mut() {
                draft.hover_spot = None;
            }
            return;
        };
        let Some(ui) = self.active().op_draft() else {
            return;
        };
        let mut draft = ui.draft.clone();
        // The preview on screen is of this drop unless ⌥ changes the move.
        let previewed = ui.hover_spot == Some(spot) && !self.modifiers.alt();
        // ⌥ held at drop upgrades the move to "with descendants".
        if self.modifiers.alt()
            && let mutations::DraftKind::Rebase { mode } = &mut draft.kind
        {
            *mode = mutations::RebaseSourceMode::WithDescendants;
        }
        // Targets resolve through the graph before the lowering's own
        // check: `op_for`'s guard only sees the `Commit` variant, so
        // a `WorkingCopy` selection naming a source commit would slip
        // through it.
        let op = match spot {
            revision_list::DropSpot::OnRow(index) => self
                .selection_at_index(index)
                .filter(|target| !self.draft_blocks_target(target))
                .and_then(|target| draft.op_for(target, mutations::PlacementKind::Onto)),
            revision_list::DropSpot::Gap { above, below } => {
                match (
                    self.selection_at_index(below),
                    self.selection_at_index(above),
                ) {
                    (Some(parent), Some(child))
                        if !self.draft_blocks_target(&parent)
                            && !self.draft_blocks_target(&child) =>
                    {
                        draft.op_for_gap(parent, child)
                    }
                    _ => None,
                }
            }
        };
        match op {
            Some(op) => {
                if previewed {
                    self.hold_applied_preview();
                }
                self.active_mut().pop_mode(ModeKind::Draft);
                self.start_mutation_op(op)
            }
            // Dropped on a source / vanished row: keep target mode.
            None => {
                if let Some(draft) = self.active_mut().op_draft_mut() {
                    draft.hover_spot = None;
                }
            }
        }
    }

    /// The preview debounce timer fired: run the simulation that was parked at
    /// kick time, unless an Idle transition cleared the request.
    fn run_parked_preview(&mut self) {
        let Some(draft) = self.active_mut().op_draft_mut() else {
            return;
        };
        let Some(request) = draft.preview_request.take().map(|request| *request) else {
            return;
        };
        // Drafts are anchored on a revision; only rebase onto trunk isn't,
        // and it never runs as a draft.
        let Some(anchor) = request.destination.anchor().cloned() else {
            return;
        };
        let draft = match request.kind {
            mutations::DraftKind::Rebase { mode } => diffui_core::PreviewRequest::Rebase {
                mode,
                sources: request.sources,
                destination: request.destination,
            },
            mutations::DraftKind::Merge => {
                // The merge's second parent is the destination's anchor
                // (gap drops resolve to the parent side, like the
                // confirm path).
                diffui_core::PreviewRequest::Merge {
                    parents: request.sources.into_iter().chain([anchor]).collect(),
                }
            }
            // Gap drops squash into the gap's parent side, the anchor.
            mutations::DraftKind::Squash => diffui_core::PreviewRequest::Squash {
                into: anchor,
                sources: request.sources,
                selection: request.selection.map(|selection| *selection),
            },
            mutations::DraftKind::New => diffui_core::PreviewRequest::NewAt {
                destination: request.destination,
            },
            mutations::DraftKind::Duplicate => diffui_core::PreviewRequest::Duplicate {
                targets: request.sources,
                destination: request.destination,
            },
            _ => match crate::revops::parked_preview_request(request) {
                Some(draft) => draft,
                None => return,
            },
        };
        let Some(tab) = self.active_tab_id() else {
            return;
        };
        let Some(state) = self.tab_mut(tab) else {
            return;
        };
        // A superseded simulation is cancelled rather than left to
        // finish against a candidate the user has already left.
        let mut effects = Vec::new();
        let (job, preview) = state.session.preview(draft);
        if let Some(previous) = state.jobs.issue(job, Pending::Preview) {
            effects.push(diffui_core::Effect::Send(diffui_core::Command::Cancel {
                job: previous,
            }));
        }
        effects.extend(preview);
        self.run_effects(tab, effects)
    }

    /// Toolbar view switcher: show the diff or the source browser.
    fn set_main_view(&mut self, mode: MainView, cx: &mut Cx) {
        if mode == self.active().main_view {
            return;
        }
        match mode {
            MainView::Diff => {
                self.active_mut().main_view = MainView::Diff;
                // The shared code widget swaps documents: restore
                // this view's saved scroll and drop the other
                // view's shaped-paragraph cache.
                self.scroll_restore_token = self.scroll_restore_token.wrapping_add(1);
                self.document_version = self.document_version.wrapping_add(1);
            }
            MainView::Source => {
                // First open browses the selected revision jumped
                // to the diff's selected file; later toggles
                // return to whatever was being browsed.
                let tab = self.active();
                let revision = tab
                    .source
                    .revision
                    .clone()
                    .unwrap_or_else(|| tab.session.selected_revision.clone());
                let jump = tab
                    .source
                    .revision
                    .is_none()
                    .then(|| {
                        tab.session
                            .document
                            .files
                            .get(tab.selected_file)
                            .map(|file| file.path.clone())
                    })
                    .flatten();
                self.open_source_browser(revision, jump)
            }
            MainView::History => self.enter_history_view(cx),
            MainView::Notes => self.active_mut().main_view = MainView::Notes,
        }
    }

    /// Drop any mode the window is no longer showing.
    ///
    /// The description editor is the one that bites: it renders inside the
    /// revision header of the diff view, so a view switch, a palette jump, or
    /// any other move off its target leaves it invisible — and, before it was a
    /// mode, still swallowing every keystroke including Esc. Popping it here
    /// means "not on screen" and "not holding the keyboard" cannot come apart.
    pub(crate) fn prune_stale_modes(&mut self) {
        // With no repository open, `view` renders the welcome screen and the
        // open-repo dialog and nothing else — so every other mode would be
        // holding the keyboard from behind a surface that never draws it.
        if self.tabs.is_empty() {
            self.cancel_credentials();
            self.modes.retain(|mode| {
                matches!(
                    mode.kind(),
                    ModeKind::OpenRepo | ModeKind::Shortcuts | ModeKind::Settings
                )
            });
            self.no_tab.modes.clear();
            return;
        }
        if let Some(&Mode::CliOutput(view)) = self.mode(ModeKind::CliOutput)
            && !self.tabs.iter().any(|tab| tab.id == view.tab)
        {
            self.pop_mode(ModeKind::CliOutput);
        }
        // A confirmation for a closed tab has nothing left to run, and its
        // stack has nothing left to submit.
        let tabs = &self.tabs;
        self.modes.retain(|mode| match mode {
            Mode::Confirm(dialog) => tabs.iter().any(|tab| tab.id == dialog.pending.tab_id()),
            Mode::StackSubmit(dialog) => tabs.iter().any(|tab| tab.id == dialog.tab),
            _ => true,
        });
        let stale = {
            let tab = self.active();
            tab.description_editor().is_some_and(|editor| {
                tab.main_view != MainView::Diff || editor.target != tab.session.selected_revision
            })
        };
        if stale {
            self.active_mut().pop_mode(ModeKind::Description);
        }
        // A reply's field is under its thread in the diff, or nowhere.
        let stale = {
            let tab = self.active();
            tab.note_reply()
                .is_some_and(|reply| !crate::notes::app::reply_on_screen(tab, reply))
        };
        if stale {
            self.active_mut().pop_mode(ModeKind::NoteReply);
        }
    }

    /// Fold a finished draft simulation into the active draft.
    fn apply_draft_preview(
        &mut self,
        tab: TabId,
        result: Result<
            (
                mutations::DraftSimulation,
                Option<std::sync::Arc<diffui_core::PostOpGraph>>,
            ),
            String,
        >,
    ) {
        let Some(target) = self.tab_mut(tab) else {
            return;
        };
        // Laid over the rows on screen now; a graph load that replaces them
        // also drops this (see `Effect::GraphReplaced`).
        let laid = match &result {
            Ok((_, Some(post))) => {
                diffui_core::PreviewGraph::arrange(post, &target.session.commits).map(|graph| {
                    crate::graph_preview::Laid {
                        version: target.session.graph_version(),
                        graph: std::rc::Rc::new(graph),
                    }
                })
            }
            _ => None,
        };
        let Some(ui) = target.op_draft_mut() else {
            return;
        };
        ui.graph = laid;
        ui.preview = match result.map(|(simulation, _)| simulation) {
            Ok(preview) => {
                // Refresh the whole-moved-set wash (branch mode's "which
                // branch is this?" answer); merge simulations and failures
                // drop it.
                ui.moved_highlight = match &preview {
                    diffui_core::DraftSimulation::Rebase(rebase) => {
                        rebase.moved_commit_ids.iter().cloned().collect()
                    }
                    _ => HashSet::new(),
                };
                DraftPreviewState::Ready(preview)
            }
            Err(error) => {
                ui.moved_highlight = HashSet::new();
                DraftPreviewState::Failed(error)
            }
        };
    }

    /// Fold a source-browser listing in. A failed re-list leaves the previous
    /// tree usable under the error banner rather than blanking the pane.
    fn apply_source_tree(
        &mut self,
        tab: TabId,
        revision: RevisionSelection,
        result: Result<Vec<diffui_core::SourceEntry>, String>,
    ) {
        let is_active_tab = self.is_active(tab);
        let Some(target) = self.tab_mut(tab) else {
            return;
        };
        // A listing for a revision the browser has since left is stale.
        if source_panel::browsed_revision(&target.source) != revision {
            return;
        }
        let state = &mut target.source;
        match result {
            Ok(entries) => {
                state.tree = Some(entries);
                state.tree_epoch = state.tree_epoch.wrapping_add(1);
                state.tree_error = None;
                // A jump scheduled before the listing arrived had no row to
                // reveal yet — re-arm it now that the selected path has one.
                // One-shot, so periodic wc re-lists don't yank the scroll back.
                let rearm = state.reveal_pending && state.selected.is_some();
                state.reveal_pending = false;
                if rearm {
                    state.reveal_token = state.reveal_token.wrapping_add(1);
                    if is_active_tab {
                        self.aim_tree_scroll_at_selected();
                    }
                }
            }
            Err(error) => state.tree_error = Some(error),
        }
    }

    fn apply_source_file(
        &mut self,
        tab: TabId,
        path: String,
        result: Result<diffui_core::SourceFileLoad, String>,
    ) {
        // Allocated up front — the lookup below borrows self.
        let doc_id = self.allocate_document_id();
        let is_active_tab = self.is_active(tab);
        let Some(target) = self.tab_mut(tab) else {
            return;
        };
        let state = &mut target.source;
        // A selection that has since moved on drops the result.
        if state.selected.as_deref() != Some(path.as_str()) {
            return;
        }
        state.loading = None;
        match result {
            Ok(load) => {
                state.file = Some(SourceFileView {
                    file: load.file,
                    line_count: load.line_count,
                    byte_len: load.byte_len,
                    binary: load.binary,
                    too_large: load.too_large,
                    doc_id,
                });
                state.file_error = None;
            }
            Err(error) => {
                state.file = None;
                state.file_error = Some(error);
            }
        }
        // Repaint the (shared) code widget with the new document.
        if is_active_tab {
            self.document_version = self.document_version.wrapping_add(1);
        }
    }

    /// Full file sources for one background highlight job: hand them to the
    /// highlighter on a blocking thread, off the actor's.
    fn apply_file_pair(
        &mut self,
        tab: TabId,
        document_id: u64,
        file_index: usize,
        old: Option<String>,
        new: Option<String>,
        cx: &mut Cx,
    ) {
        let Some(target) = self.tab_mut(tab) else {
            return;
        };
        if target.session.document_id != document_id {
            return;
        }
        let Some(file) = target.session.document.files.get(file_index).cloned() else {
            return;
        };
        // Tens of milliseconds on a large file, plus mapping every span back
        // to its diff line: too long for the UI thread, and the actor's has
        // commands to serve.
        Self::run_async_on(
            async move {
                tokio::task::spawn_blocking(move || {
                    diffui_core::syntax::highlight_file(file, old.as_deref(), new.as_deref())
                })
                .await
                .unwrap_or_default()
            },
            crate::root::PaneSet::MAIN,
            cx,
            move |this, spans, _| this.on_file_highlighted(document_id, file_index, spans),
        );
    }

    /// A fetch finished. "Up to date" when jj found nothing to change;
    /// otherwise name what was fetched (the activity title may be
    /// ellipsized, the subtitle shows it in full). jj's first warning rides
    /// along in the summary; every line of jj's and git's output goes to the
    /// row's expanded output, warnings first.
    fn finish_fetch(
        &mut self,
        tab: TabId,
        activity_id: activity::ActivityId,
        target: FetchTarget,
        result: Result<diffui_core::FetchOutcome, String>,
    ) {
        let summary = result.as_ref().ok().map(|outcome| {
            let mut summary = if !outcome.changed {
                "Fetched \u{b7} up to date".to_owned()
            } else {
                match &target {
                    FetchTarget::Default if !outcome.remotes.is_empty() => {
                        format!("Fetched {}", outcome.remotes.join(", "))
                    }
                    FetchTarget::Default => "Fetched".to_owned(),
                    FetchTarget::AllRemotes => "Fetched all remotes".to_owned(),
                    FetchTarget::RemoteBranch { remote, branch } => {
                        format!("Fetched {remote}/{branch}")
                    }
                }
            };
            if let Some(first) = outcome.warnings.first() {
                summary.push_str(" \u{b7} ");
                summary.push_str(first);
                if outcome.warnings.len() > 1 {
                    summary.push_str(&format!(" (+{} more)", outcome.warnings.len() - 1));
                }
            }
            summary
        });
        let result = result.map(|outcome| {
            outcome
                .warnings
                .iter()
                .map(|warning| format!("Warning: {warning}"))
                .chain(outcome.output)
                .collect::<Vec<_>>()
        });
        let ok = result.is_ok();
        self.forge_after_fetch(tab, ok);
        self.plugins_after_fetch(tab, ok);
        self.finish_activity_row(tab, activity_id, result, summary);
        if ok {
            let effects = match self.tab_mut(tab) {
                Some(state) => state.session.snapshot(RefreshOrigin::Focus),
                None => Vec::new(),
            };
            self.run_effects(tab, effects);
        }
    }

    /// A mutation finished. Success resolves its activity and arms the row's
    /// one-click undo; an immutable rejection re-raises the confirmation with
    /// the op intact and the override armed, because the pre-flight can only
    /// see rows the UI directly addressed — a computed-set member (a rebase's
    /// descendant, an insert-after target's child) surfaces only here.
    fn finish_mutation(
        &mut self,
        tab: TabId,
        pending: PendingMutation,
        result: Result<mutations::MutationOutcome, diffui_core::RepoError>,
    ) {
        self.forge_after_mutation(tab, &pending, &result);
        self.plugins_after_mutation(tab, &pending, &result);
        let activity_id = pending.activity_id;
        let description_save = self.tab_mut(tab).is_some_and(|target| {
            target
                .description_editor()
                .as_ref()
                .is_some_and(|editor| editor.saving_activity == Some(activity_id))
        });
        match result {
            Ok(outcome) => {
                if let Some(log) = self.activity_log_for(tab) {
                    if !outcome.output.is_empty() {
                        log.extend_output(activity_id, outcome.output.clone());
                    }
                    log.finish(
                        activity_id,
                        activity::ActivityStatus::Done,
                        Some(outcome.message.clone()),
                    );
                    if let Some(operation_id) = outcome.operation_id.clone() {
                        log.set_undo_op(activity_id, operation_id);
                    }
                }
                if description_save && let Some(target) = self.tab_mut(tab) {
                    target.pop_mode(ModeKind::Description);
                }
                self.marker_save_finished(tab, activity_id, true);
            }
            Err(diffui_core::RepoError::Immutable { short_id }) => {
                self.confirm_immutable(pending, &[short_id], true)
            }
            Err(diffui_core::RepoError::PushRejected(rejection)) => {
                self.push_rejected(pending, *rejection)
            }
            Err(diffui_core::RepoError::UndoesPush { summary }) => {
                self.confirm_push_undo(pending, &summary)
            }
            Err(error) => {
                let error = error.to_string();
                if description_save
                    && let Some(editor) = self
                        .tab_mut(tab)
                        .and_then(|target| target.description_editor_mut())
                {
                    editor.saving_activity = None;
                }
                self.marker_save_finished(tab, activity_id, false);
                self.finish_activity_row(tab, activity_id, Err(error), None)
            }
        }
    }

    /// Send the next mutation `tab` is holding, once the one before it has
    /// reported. Called after the projection has folded the completion in, so
    /// its slot is genuinely free by then.
    fn drain_queued_mutation(&mut self, tab: TabId) {
        let Some(state) = self.tab_mut(tab) else {
            return;
        };
        if state.jobs.mutation().is_some() || state.session.mutation_in_flight() {
            return;
        }
        if let Some(next) = state.queued_mutations.pop_front() {
            self.dispatch_mutation(next)
        }
    }

    /// The backwards-bookmark-move check resolved: run the move, or raise the
    /// confirmation the jj CLI's `--allow-backwards` stands for.
    fn apply_bookmark_check(
        &mut self,
        tab: TabId,
        pending: PendingMutation,
        result: Result<bool, String>,
    ) {
        // A check that failed can't tell a backwards move from a fast-forward,
        // and running it anyway would let a backwards move-and-push rewrite
        // the remote with no confirmation. Fail closed: report, don't move.
        let backwards = match result {
            Ok(backwards) => backwards,
            Err(error) => {
                return self.finish_activity_row(
                    pending.tab_id,
                    pending.activity_id,
                    Err(format!(
                        "couldn't check whether the move is backwards, so nothing was \
                         moved: {error}"
                    )),
                    None,
                );
            }
        };
        let mutations::MutationOp::MoveBookmark {
            name,
            to,
            push_remote,
        } = &pending.op
        else {
            return self.run_mutation(pending);
        };
        if !backwards {
            return self.run_mutation_checking_wc_push(pending);
        }
        let Some(state) = self.tab(tab) else {
            return;
        };
        let target = state.revision_prose(to);
        // A conflicted bookmark also lands here (it has no single commit to be
        // "a descendant of"), but there the move *is* the fix — the dialog
        // explains the resolution rather than warning about a backwards move
        // that isn't the story.
        let conflicted_sides = state
            .session
            .bookmarks
            .bookmarks
            .iter()
            .find(|b| b.name == *name)
            .filter(|b| b.is_conflicted())
            .map(|b| b.local_targets.len());
        let (title, mut body) = match conflicted_sides {
            Some(sides) => (
                Prose::from("Resolve conflicted bookmark ")
                    .bookmark(name)
                    .text("?"),
                Prose::new()
                    .bookmark(name)
                    .text(format!(" points at {sides} commits. Moving it to "))
                    .then(target)
                    .text(" picks that one."),
            ),
            None => (
                Prose::from("Move ").bookmark(name).text(" backwards?"),
                target
                    .text(" is behind or beside where ")
                    .bookmark(name)
                    .text(" is now."),
            ),
        };
        // A move that also pushes rewrites the remote branch — say so before
        // the user commits to it.
        let confirm_label = match (push_remote, conflicted_sides) {
            (Some(remote), None) => {
                body = body
                    .text(" The push moves it on ")
                    .remote(remote)
                    .text(" too.");
                "Move & push anyway".to_owned()
            }
            (Some(remote), Some(_)) => {
                body = body.text(" Then pushes it to ").remote(remote).text(".");
                "Move, resolve & push".to_owned()
            }
            (None, Some(_)) => "Move & resolve".to_owned(),
            (None, None) => "Move anyway".to_owned(),
        };
        if state.publishes_working_copy(&pending.op) {
            body = body
                .text(" ")
                .then(crate::bookmarks::working_copy_push_warning());
        }
        self.ask(ConfirmDialog {
            title,
            body,
            confirm_label,
            look: Default::default(),
            pending: crate::Held::Mutation(pending),
        });
    }

    /// Record an operation's result on `tab`'s log, toasting a failure so it is
    /// impossible to miss. The projection reports what happened to the *view*;
    /// the activity row belongs to whoever minted its id.
    fn finish_activity_row(
        &mut self,
        tab: TabId,
        activity_id: activity::ActivityId,
        result: Result<Vec<String>, String>,
        summary: Option<String>,
    ) {
        let mut failure: Option<(Prose, String)> = None;
        if let Some(log) = self.activity_log_for(tab) {
            match result {
                Ok(lines) => {
                    log.extend_output(activity_id, lines);
                    log.finish(activity_id, activity::ActivityStatus::Done, summary);
                }
                // The user said no to git's credential prompt: not a failure.
                Err(error) if diffui_core::askpass::is_cancelled(&error) => {
                    let title = log
                        .label(activity_id)
                        .map(|label| label.clone().text(" cancelled"))
                        .unwrap_or_else(|| "Cancelled".into());
                    let note = "Declined at the credential prompt".to_owned();
                    failure = Some((title, note.clone()));
                    log.finish(activity_id, activity::ActivityStatus::Cancelled, Some(note));
                }
                Err(error) => {
                    let title = log
                        .label(activity_id)
                        .map(|label| label.clone().text(" failed"))
                        .unwrap_or_else(|| "Operation failed".into());
                    failure = Some((title, error.clone()));
                    log.append_output(activity_id, error.clone());
                    log.finish(activity_id, activity::ActivityStatus::Error, Some(error));
                }
            }
        }
        if let Some((title, error)) = failure {
            self.push_error_toast(title, &error);
        }
    }

    /// Open (or re-focus) the source browser at `revision`, optionally jumped
    /// to `jump` — the entry point behind the toolbar switcher, the revision
    /// context menu, file-tree right-clicks, and the diff view's per-file
    /// browse button. Repo tabs only; a PR tab has no tree to browse.
    pub(crate) fn open_source_browser(
        &mut self,
        revision: RevisionSelection,
        jump: Option<String>,
    ) {
        let Some(tab) = self.active_tab_id() else {
            return;
        };
        let target = self.active_mut();
        if target.repository.is_none() {
            return;
        }
        // The description editor lives in the diff view's revision header, so
        // leaving that view closes it. An unsaved edit blocks the move instead,
        // the same way it blocks a revision or tab switch.
        if let Some(editor) = target.description_editor_mut() {
            if editor.is_dirty() || editor.saving_activity.is_some() {
                editor.switch_blocked = true;
                return;
            }
            self.active_mut().pop_mode(ModeKind::Description);
        }
        let target = self.active_mut();
        target.main_view = MainView::Source;

        let changed = target.source.revision.as_ref() != Some(&revision);
        let is_working_copy = matches!(revision, RevisionSelection::WorkingCopy);
        // Commits are immutable — their listing is reusable as-is. The
        // working copy re-lists on every open so the browser mirrors the
        // disk right now.
        let need_tree = changed
            || is_working_copy
            || target.source.tree.is_none()
            || target.source.tree_error.is_some();

        if changed {
            target.source.revision = Some(revision.clone());
            // The old revision's listing is wrong for the new one; clear so
            // the sidebar shows the loading state instead of stale rows.
            // Expansion state, lazily-listed ignored dirs, and the selected
            // path survive — most paths exist across revisions (and the
            // ignored-dir markers vanish from non-wc listings, hiding the
            // saved children automatically), which is what makes "browse
            // this file at another revision" feel continuous.
            target.source.tree = None;
            target.source.tree_epoch = target.source.tree_epoch.wrapping_add(1);
            target.source.tree_error = None;
            target.source.file_error = None;
        }
        if need_tree {
            target.source.version = target.source.version.wrapping_add(1);
            target.source.tree_error = None;
        }

        let jumped = jump.is_some();
        if let Some(path) = jump {
            // Expand every ancestor so the reveal target row exists (chain-
            // compacted dir rows key on full prefixes, which this covers).
            let mut prefix = String::new();
            for component in path.split('/') {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(component);
                target.source.expanded.insert(prefix.clone());
            }
            if target.source.selected.as_deref() != Some(path.as_str()) {
                target.source.file = None;
                target.source.scroll_offset = 0.0;
            }
            target.source.selected = Some(path);
            target.source.file_error = None;
            target.source.reveal_token = target.source.reveal_token.wrapping_add(1);
            // A jump also bumps the scroll-restore token (the switched-in
            // widget must drop the other view's offset), and a restore
            // scheduled in the same render pass as a reveal wins over it —
            // so the reveal alone can't be trusted to land. When the target
            // row is computable now, aim the restore offset at it; when the
            // listing is still in flight, its arrival re-fires the reveal
            // (which then runs in a restore-free pass).
            target.source.reveal_pending = need_tree;
        }

        let need_file = target.source.selected.is_some()
            && (changed
                || jumped
                || is_working_copy
                || (target.source.file.is_none() && target.source.file_error.is_none()));

        // The shared code widget swaps documents: restore this view's saved
        // scroll and drop the other view's shaped-paragraph cache.
        self.scroll_restore_token = self.scroll_restore_token.wrapping_add(1);
        self.document_version = self.document_version.wrapping_add(1);
        if jumped && !need_tree {
            self.aim_tree_scroll_at_selected();
        }

        if need_tree {
            self.kick_source_tree_load(tab);
        }
        if need_file {
            self.kick_source_file_load(tab);
        }
    }

    /// Point the source sidebar's saved scroll at the selected file's row
    /// (a bit of context above it), so the next scroll *restore* lands
    /// showing it. Used on jumps, where the same-pass restore outranks the
    /// reveal (see `open_source_browser`).
    fn aim_tree_scroll_at_selected(&mut self) {
        const CONTEXT_ABOVE: f64 = 200.0;
        let Some(selected) = self.active().source.selected.clone() else {
            return;
        };
        let (entries, rows) = self.source_entries_and_rows();
        let Some(entry_index) = entries
            .iter()
            .position(|entry| !entry.is_dir && entry.path == selected)
        else {
            return;
        };
        let Some(display) = rows.iter().position(|row| {
            matches!(row, diffui_core::SourceTreeRow::File { entry_index: e, .. } if *e == entry_index)
        }) else {
            return;
        };
        let row_top = revision_list::REVISION_ROW_HEIGHT as f64
            + display as f64 * revision_list::FILE_ROW_HEIGHT as f64;
        self.active_mut().source.tree_scroll_offset = (row_top - CONTEXT_ABOVE).max(0.0);
    }

    /// Keyboard file navigation (j/k) in the source browser: move the
    /// selection to the next/previous *file* row among the currently visible
    /// tree rows (collapsed dirs stay skipped) and load it.
    fn source_select_neighbor(&mut self, delta: i32) {
        let (entries, rows) = self.source_entries_and_rows();
        let file_rows: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter_map(|(display, row)| {
                matches!(row, diffui_core::SourceTreeRow::File { .. }).then_some(display)
            })
            .collect();
        if file_rows.is_empty() {
            return;
        }
        let selected_entry = self.active().source.selected.as_deref().and_then(|path| {
            entries
                .iter()
                .position(|entry| !entry.is_dir && entry.path == path)
        });
        let current_pos = selected_entry.and_then(|entry_index| {
            file_rows.iter().position(|&display| {
                matches!(
                    rows[display],
                    diffui_core::SourceTreeRow::File { entry_index: e, .. } if e == entry_index
                )
            })
        });
        let next_pos = match current_pos {
            Some(pos) => (pos as i32 + delta).clamp(0, file_rows.len() as i32 - 1) as usize,
            None => 0,
        };
        let diffui_core::SourceTreeRow::File { entry_index, .. } = rows[file_rows[next_pos]] else {
            return;
        };
        let Some(path) = entries.get(entry_index).map(|entry| entry.path.clone()) else {
            return;
        };
        let target = self.active_mut();
        target.source.reveal_token = target.source.reveal_token.wrapping_add(1);
        self.select_source_file(path)
    }

    /// Select `path` in the source browser and load its contents (a sidebar
    /// click or keyboard nav). The previous file stays visible until the new
    /// one lands, mirroring how a revision switch keeps the prior diff.
    fn select_source_file(&mut self, path: String) {
        let Some(tab) = self.active_tab_id() else {
            return;
        };
        let target = self.active_mut();
        let reselect = target.source.selected.as_deref() == Some(path.as_str());
        if reselect && (target.source.file.is_some() || target.source.loading.is_some()) {
            return;
        }
        if !reselect {
            target.source.scroll_offset = 0.0;
        }
        target.source.selected = Some(path);
        target.source.file_error = None;
        self.kick_source_file_load(tab)
    }

    /// Ask for the tree listing of `tab`'s browsed revision.
    fn kick_source_tree_load(&mut self, tab: TabId) {
        let Some(target) = self.tab_mut(tab) else {
            return;
        };
        if !target.session.capabilities.browse {
            return;
        }
        let revision = source_panel::browsed_revision(&target.source);
        let job = target.session.next_job();
        target.jobs.issue(job, Pending::Tree(revision.clone()));
        self.send(tab, diffui_core::Command::ListTree { job, revision })
    }

    /// Ask for the contents of `tab`'s browser selection.
    fn kick_source_file_load(&mut self, tab: TabId) {
        let Some(target) = self.tab_mut(tab) else {
            return;
        };
        if !target.session.capabilities.browse {
            return;
        }
        let Some(path) = target.source.selected.clone() else {
            return;
        };
        target.source.loading = Some(path.clone());
        let revision = source_panel::browsed_revision(&target.source);
        let job = target.session.next_job();
        target.jobs.issue(job, Pending::File(path.clone()));
        self.send(
            tab,
            diffui_core::Command::ReadFile {
                job,
                revision,
                path,
            },
        )
    }

    /// Re-list + re-read `tab`'s browser when it's showing the working copy —
    /// called when a snapshot lands, so the browsed "directory" tracks the
    /// disk.
    fn refresh_source_if_working_copy(&mut self, tab: TabId, cx: &mut Cx) {
        let Some(target) = self.tab_mut(tab) else {
            return;
        };
        if target.main_view != MainView::Source
            || !matches!(target.source.revision, Some(RevisionSelection::WorkingCopy))
        {
            return;
        }
        let reload_file = target.source.selected.is_some();
        // Previously-expanded ignored dirs re-list too, so an open `target/`
        // exploration tracks the disk like the rest of the tree.
        let dirs: Vec<String> = target.source.dir_children.keys().cloned().collect();
        self.kick_source_tree_load(tab);
        if reload_file {
            self.kick_source_file_load(tab);
        }
        for dir in dirs {
            self.list_ignored_dir(tab, dir, cx);
        }
    }

    /// Hand one command to `tab`'s actor, down its channel.
    pub(crate) fn send(&mut self, tab: TabId, command: diffui_core::Command) {
        if let Some(handle) = self.tab_mut(tab).and_then(|target| target.handle.clone()) {
            handle.send(command);
        }
    }

    /// The composed source entries + their flattened display rows for the
    /// active tab (memoized — see [`source_panel::SourceTreeCache`]). Row
    /// indices point into the returned entries, so consumers take them as a
    /// pair.
    pub(crate) fn source_entries_and_rows(
        &self,
    ) -> (
        std::rc::Rc<Vec<diffui_core::SourceEntry>>,
        std::rc::Rc<Vec<diffui_core::SourceTreeRow>>,
    ) {
        let tab = self.active();
        tab.source_tree_cache
            .borrow_mut()
            .entries_and_rows(&tab.source)
    }

    /// List one level of an unenumerated ignored directory. Ignored content
    /// exists only on disk, so this reads the filesystem directly rather than
    /// going through the actor's tree, off the UI thread: a slow volume
    /// mustn't stall a frame.
    fn list_ignored_dir(&mut self, tab: TabId, dir: String, cx: &mut Cx) {
        // What jj ignores is only on the disk, and this reads the disk here.
        let Some(repository) = self
            .tab(tab)
            .filter(|target| target.remote.is_none())
            .and_then(|target| target.repository.clone())
        else {
            return;
        };
        Self::run_async(
            async move {
                tokio::task::spawn_blocking(move || {
                    let listed = diffui_core::list_ignored_dir(&repository, &dir)
                        .map_err(|error| format!("{error:#}"));
                    (dir, listed)
                })
                .await
            },
            cx,
            move |this, listed, _| {
                if let Ok((dir, listed)) = listed {
                    this.ignored_dir_listed(tab, dir, listed);
                }
            },
        );
    }

    fn ignored_dir_listed(
        &mut self,
        tab: TabId,
        dir: String,
        listed: Result<Vec<diffui_core::SourceEntry>, String>,
    ) {
        let Some(target) = self.tab_mut(tab) else {
            return;
        };
        // Collapsed before its first listing landed: nothing wants it.
        let source = &target.source;
        if !source.expanded.contains(&dir) && !source.dir_children.contains_key(&dir) {
            return;
        }
        match listed {
            Ok(entries) => {
                target.source.dir_children.insert(dir, entries);
                target.source.tree_epoch = target.source.tree_epoch.wrapping_add(1);
            }
            // Surface a failed readdir in the tree banner; the row stays
            // unlisted so the click can retry.
            Err(error) => {
                target.source.expanded.remove(&dir);
                target.source.tree_error = Some(error);
            }
        }
    }

    /// Recompute find matches immediately (no debounce). Used by toggle
    /// presses where the user's intent is immediate.
    pub(crate) fn refind_now(&mut self) {
        let target = self.active_mut();
        target.find_debounce.cancel();
        let Some(state) = target.find() else {
            return;
        };
        let (matches, error) = find::compute_matches(state, target.find_files());
        if let Some(state) = self.active_mut().find_mut() {
            state.matches = matches;
            state.error = error;
            state.active = if state.matches.is_empty() {
                None
            } else {
                Some(0)
            };
            state.scroll_token = state.scroll_token.wrapping_add(1);
        }
    }

    /// Recompute `tab`'s find matches against the document it now holds.
    /// A document replacement — a reload, a working-copy edit, a PR tab
    /// swapping in its cached diff — leaves the old matches indexing text
    /// that is gone: their byte ranges paint highlights over unrelated code
    /// and the count lies until the user's next keystroke.
    ///
    /// The active match keeps its position (clamped) and `scroll_token` is
    /// deliberately left alone: the user didn't ask to jump, and a repaint
    /// can land while they are reading somewhere else entirely.
    fn refind_tab(&mut self, tab: TabId) {
        let Some(target) = self.tab_mut(tab) else {
            return;
        };
        let Some(state) = target.find() else {
            return;
        };
        if state.query.is_empty() {
            return;
        }
        let (matches, error) = find::compute_matches(state, target.find_files());
        let Some(state) = target.find_mut() else {
            return;
        };
        let active = state.active.unwrap_or(0);
        state.active = (!matches.is_empty()).then(|| active.min(matches.len() - 1));
        state.matches = matches;
        state.error = error;
    }

    pub(crate) fn find_advance(&mut self, delta: i32) {
        let Some(state) = self.active_mut().find_mut() else {
            return;
        };
        if state.matches.is_empty() {
            return;
        }
        let len = state.matches.len() as i32;
        let current = state.active.map(|i| i as i32).unwrap_or(0);
        let next = (current + delta).rem_euclid(len);
        state.active = Some(next as usize);
        state.scroll_token = state.scroll_token.wrapping_add(1);
    }

    /// Handle ⏎ in the palette. In `:` commit-search mode the all-commits scan
    /// is deferred to here (too slow to run per keystroke on a 1M-commit repo):
    /// the first ⏎ runs the scan and shows results; once searched, ⏎ accepts the
    /// highlighted row like any other mode.
    pub(crate) fn palette_submit(&mut self, cx: &mut Cx) {
        if self.command_line().is_some() {
            return self.command_line_submit(cx);
        }
        let Some(mut state) = self.take_palette() else {
            return;
        };
        let trigger_search = state.top().is_some_and(|column| {
            matches!(column.source, ColumnSource::Root)
                && !column.searched
                && palette::revision_mode_needle(&column.query)
                    .is_some_and(|needle| !needle.trim().is_empty())
        });
        if trigger_search {
            if let Some(column) = state.top_mut() {
                column.searched = true;
                column.dirty = false;
                column.selected = 0;
                // Back to the top for the new results. The pending debounced
                // recompute finds the column clean and leaves them be.
                column.query_version = column.query_version.wrapping_add(1);
                // The palette is out of the mode stack here (taken above), so
                // this borrows `self` cleanly while mutating the detached
                // column.
                palette::recompute_matches(column, self, true);
                // The loaded rows answer at once; all history follows.
                let needle = palette::revision_mode_needle(&column.query).unwrap_or_default();
                if let Some(job) = column.history.take() {
                    self.cancel_history_search(job);
                }
                column.history = self.start_history_search(needle.trim());
            }
            self.push_mode(Mode::Palette(state));
            return;
        }
        self.push_mode(Mode::Palette(state));
        self.palette_accept_current(cx)
    }

    /// Re-run the matcher now if the top column's rows are for an older query.
    ///
    /// Matching is debounced, so between the last keystroke and its recompute
    /// the visible rows belong to a query the user has already typed past.
    /// Accepting then runs whatever happened to be highlighted — for a stale
    /// list that is a different command from the one on screen. Recomputing
    /// synchronously costs one match pass on the accept keystroke and makes the
    /// row that runs the row the user is looking at.
    fn palette_recompute_if_dirty(&mut self) {
        let dirty = self
            .palette()
            .and_then(|state| state.top())
            .is_some_and(|column| column.dirty);
        if !dirty {
            return;
        }
        let Some(mut state) = self.take_palette() else {
            return;
        };
        if let Some(column) = state.top_mut() {
            column.dirty = false;
            column.selected = 0;
            // The debounced recompute still in flight finds the column clean
            // and leaves what we just settled alone.
            column.query_version = column.query_version.wrapping_add(1);
            palette::recompute_matches(column, self, false);
        }
        self.push_mode(Mode::Palette(state));
    }

    /// Execute the highlighted result in the rightmost column, with its
    /// follow-up state (closing the palette, focusing input, etc.).
    pub(crate) fn palette_accept_current(&mut self, cx: &mut Cx) {
        self.palette_recompute_if_dirty();
        let Some(state) = self.palette() else {
            return;
        };
        let Some(top) = state.top() else {
            return;
        };
        let Some(selected) = top.matches.get(top.selected) else {
            return;
        };
        // A greyed row says why it can't run; accepting it does nothing.
        if selected.disabled.is_some() {
            return;
        }
        let item = selected.item.clone();
        let target = match &top.source {
            ColumnSource::Root => None,
            ColumnSource::Actions(target) => Some(target.clone()),
            ColumnSource::Choose { run, .. } => {
                let run = *run;
                let ResultRef::Choice(choice) = item else {
                    return;
                };
                self.pop_mode(ModeKind::Palette);
                return self.user_prompt_answered(run, Some(choice), cx);
            }
        };

        match (target, &item) {
            // Top-level: command rows run directly; revision/file rows
            // primary-action without going through the Actions column.
            (None, ResultRef::Command(id)) => {
                let id = id.clone();
                self.recents.push_command(id.clone());
                self.recents.save();
                self.pop_mode(ModeKind::Palette);
                self.run_command(&id, CommandArg::None, cx)
            }
            // A history search's hit the graph hasn't loaded since.
            (None, ResultRef::Commit { commit, .. })
                if let Some(hit) = selected.found.clone()
                    && self
                        .active()
                        .session
                        .commits
                        .find_by_commit_id(commit)
                        .is_none() =>
            {
                self.pop_mode(ModeKind::Palette);
                self.open_found_commit(&hit)
            }
            (None, ResultRef::WorkingCopy | ResultRef::Commit { .. } | ResultRef::Bookmark(_)) => {
                self.pop_mode(ModeKind::Palette);
                self.perform(Action::JumpToResult(item), cx)
            }
            (None, ResultRef::File(path)) => {
                let path = path.clone();
                self.pop_mode(ModeKind::Palette);
                self.perform(Action::JumpToFile(path), cx)
            }
            (None, ResultRef::Tab(id)) => {
                let id = *id;
                self.pop_mode(ModeKind::Palette);
                self.perform(Action::SelectTab(id), cx)
            }
            // Actions column: the row is always a Command — run it against
            // the column's target.
            (Some(target), ResultRef::Command(id)) => {
                let id = id.clone();
                self.recents.push_command(id.clone());
                self.recents.save();
                self.pop_mode(ModeKind::Palette);
                self.run_command(&id, CommandArg::Result(target), cx)
            }
            _ => {}
        }
    }

    pub(crate) fn jump_to_revision_ref(&mut self, target: &ResultRef) {
        if let Some(selection) = revision_selection(target, self) {
            self.jump_to_selection(selection);
        }
    }

    /// Ask the active tab's repository to search all history for `needle`.
    /// `None` when it has no history to search (a pull request).
    fn start_history_search(&mut self, needle: &str) -> Option<diffui_core::JobId> {
        let tab = self.active_tab_id()?;
        let state = self.tab_mut(tab)?;
        if !state.session.capabilities.graph {
            return None;
        }
        let (job, effects) = state.session.search_commits(needle);
        if let Some(old) = state
            .jobs
            .issue(job, Pending::CommitSearch(needle.to_owned()))
            && let Some(handle) = &state.handle
        {
            handle.send(diffui_core::Command::Cancel { job: old });
        }
        self.run_effects(tab, effects);
        Some(job)
    }

    /// Stop a history search the palette no longer wants.
    fn cancel_history_search(&mut self, job: diffui_core::JobId) {
        let Some(tab) = self.active_tab_id() else {
            return;
        };
        if let Some(state) = self.tab_mut(tab)
            && state.jobs.take(job).is_some()
            && let Some(handle) = &state.handle
        {
            handle.send(diffui_core::Command::Cancel { job });
        }
    }

    /// A history search answered: merge its hits into the `:` column that
    /// asked, if that column still waits on this very search.
    fn palette_history_found(
        &mut self,
        tab: TabId,
        job: diffui_core::JobId,
        hits: Vec<diffui_core::commit_search::CommitHit>,
    ) {
        if !self.is_active(tab) {
            return;
        }
        let Some(mut state) = self.take_palette() else {
            return;
        };
        if let Some(column) = state.stack.first_mut()
            && column.history == Some(job)
        {
            column.history = None;
            palette::merge_found(column, self, hits);
        }
        self.push_mode(Mode::Palette(state));
    }

    /// Open a history search's hit that the graph hasn't loaded: show its
    /// diff by commit id. A hit the log holds selects once the walk still
    /// streaming reaches it; one outside the log is shown as is, and the
    /// toast says so rather than the log quietly widening.
    pub(crate) fn open_found_commit(&mut self, hit: &diffui_core::commit_search::CommitHit) {
        self.recents.push_revision(hit.change_id.clone());
        self.recents.save();
        let streaming = self.active().session.streaming();
        self.jump_to_selection(RevisionSelection::Commit(hit.commit_id.clone()));
        if !(hit.in_log && streaming) {
            self.push_info_toast("Not in the current log", "Showing its diff.");
        }
    }

    /// Show `selection`, revealing its row once its diff lands.
    pub(crate) fn jump_to_selection(&mut self, selection: RevisionSelection) {
        let Some(tab) = self.active_tab_id() else {
            return;
        };
        let state = self.active_mut();
        // An unsaved description edit blocks a jump exactly as it blocks a row
        // click: the editor is bound to the revision on screen, so moving off
        // it would either drop the text or leave the editor open over someone
        // else's diff.
        if state.session.selected_revision != selection
            && let Some(editor) = state.description_editor_mut()
            && (editor.is_dirty() || editor.saving_activity.is_some())
        {
            editor.switch_blocked = true;
            return;
        }
        let state = self.active_mut();

        let leaves_range = crate::range::browsing_leaves(&state.session);

        // Already current — no load, no async wait, bump the token now so
        // the next render scrolls the sidebar row into view.
        if state.session.selected_revision == selection && !leaves_range {
            state.revision_reveal_token = state.revision_reveal_token.wrapping_add(1);
            return;
        }

        // A load is already in flight for the same revision; piggyback so the
        // eventual `DiffLoaded` bumps the token for us.
        if state.session.diff_pending() == Some(&selection) && !leaves_range {
            state.pending_revision_reveal = true;
            return;
        }
        // Deferred bump — see the comment on `pending_revision_reveal`.
        state.pending_revision_reveal = true;
        let effects = state.session.browse(selection);
        self.run_effects(tab, effects)
    }

    pub(crate) fn jump_to_file_path(&mut self, path: &str) {
        if let Some(index) = self
            .active_mut()
            .session
            .document
            .files
            .iter()
            .position(|f| f.path == path)
        {
            self.active_mut().selected_file = index;
            self.reveal_selected_file_in_tree();
        }
    }

    /// Expand any collapsed ancestors of the selected file so its tree row
    /// is visible (selection moved by j/k, the palette, or the diff scroll
    /// spy may land inside a collapsed directory).
    pub(crate) fn reveal_selected_file_in_tree(&mut self) {
        let target = self.active_mut();
        if target.collapsed_dirs.is_empty() {
            return;
        }
        let Some(file) = target.session.document.files.get(target.selected_file) else {
            return;
        };
        let path = file.path.clone();
        target
            .collapsed_dirs
            .retain(|dir| !path.starts_with(&format!("{dir}/")));
    }

    /// Fold `tab`'s working copy into `@`. The projection decides whether to
    /// run now or coalesce behind work already in flight; a browsed working
    /// copy re-lists when the snapshot lands (see [`Self::on_repo_event`]).
    pub(crate) fn start_repository_snapshot(&mut self, tab: TabId, origin: RefreshOrigin) {
        let effects = match self.tab_mut(tab) {
            Some(target) => target.session.snapshot(origin),
            None => Vec::new(),
        };
        {
            self.run_effects(tab, effects);
        }
    }

    /// Switch every open tab to refresh `mode`. A tab whose actor isn't up
    /// yet gets it again when it is.
    pub(crate) fn set_refresh_mode(&mut self, mode: diffui_core::RefreshMode) {
        self.config.refresh = mode;
        for index in 0..self.tabs.len() {
            let id = self.tabs[index].id;
            let effects = self.tabs[index].state.session.set_refresh_mode(mode);
            self.run_effects(id, effects);
        }
    }

    pub(crate) fn sort_by_proximity<T>(
        &self,
        items: &mut [T],
        reference: Option<&str>,
        target_of: impl Fn(&T) -> &str,
    ) {
        let index_of = self
            .active()
            .session
            .commit_indices(items.iter().map(&target_of).chain(reference));
        let reference_index = reference.and_then(|r| index_of.get(r).copied());
        items.sort_by_key(|item| proximity_key(&index_of, reference_index, target_of(item)));
    }

    /// Every known remote-tracking bookmark as `(branch, remote)`, ordered
    /// nearest-first to the working copy (alphabetical tiebreak). Shared by the
    /// native fetch menu and the overlay fallback so they list identically.
    pub(crate) fn remote_branches_by_proximity(&self) -> Vec<(String, String)> {
        // (branch, remote, target-commit-hex) per known remote bookmark.
        let mut branches: Vec<(String, String, String)> = self
            .active()
            .session
            .bookmarks
            .bookmarks
            .iter()
            .flat_map(|entry| {
                entry
                    .remotes
                    .iter()
                    .map(move |r| (entry.name.clone(), r.remote.clone(), r.target.clone()))
            })
            .collect();
        branches.sort(); // alphabetical baseline (stable tiebreak below)
        branches.dedup();
        let reference = self.active().session.bookmarks.working_copy_commit.clone();
        self.sort_by_proximity(&mut branches, reference.as_deref(), |(_, _, t)| t.as_str());
        branches
            .into_iter()
            .map(|(branch, remote, _)| (branch, remote))
            .collect()
    }

    /// Hand out the next document identity (monotonic across every tab).
    pub(crate) fn allocate_document_id(&mut self) -> u64 {
        self.next_document_id = self.next_document_id.wrapping_add(1);
        self.next_document_id
    }

    /// Drain the highlight queue of document `id`, keeping a couple of reads in
    /// flight. Each asks the actor for the file's full old/new sources — one
    /// command on a repository that is already open, where every highlight used
    /// to open a workspace of its own.
    pub(crate) fn spawn_highlights(&mut self, document_id: u64) {
        const HIGHLIGHT_CONCURRENCY: usize = 2;

        let Some((tab, _)) = self.document_target_mut(document_id) else {
            return;
        };
        let Some(target) = self.tab_mut(tab) else {
            return;
        };
        let Some(handle) = target.handle.clone() else {
            return;
        };
        let revision = target.session.selected_revision.clone();
        let base = target.session.document_base.clone();
        let mut commands = Vec::new();
        while target.session.highlight_in_flight < HIGHLIGHT_CONCURRENCY {
            let Some(file_index) = target.session.highlight_pending.pop_front() else {
                break;
            };
            let Some(file) = target.session.document.files.get(file_index) else {
                continue;
            };
            let (path, old_path) = (file.path.clone(), file.old_path.clone());
            target.session.highlight_in_flight += 1;
            let job = target.session.next_job();
            target
                .jobs
                .issue(job, Pending::FilePair(document_id, file_index));
            commands.push(diffui_core::Command::FilePair {
                job,
                revision: revision.clone(),
                path,
                old_path,
                base: base.clone(),
            });
        }
        for command in commands {
            handle.send(command);
        }
    }

    /// Start (or restart) the load for `tab` once its actor is up.
    ///
    /// A never-loaded tab streams its graph progressively — there is nothing on
    /// screen to preserve. A tab that already has one gets a snapshot instead,
    /// whose op-fingerprint dedup makes it free when nothing changed and a full
    /// reload when an external operation actually landed.
    pub(crate) fn start_tab_load(&mut self, tab: TabId) {
        let Some(target) = self.tab_mut(tab) else {
            return;
        };
        // A repository on another machine got its default with the
        // server's answer.
        if target.default_revset.is_none() && target.remote.is_none() {
            target.default_revset = Some(
                target
                    .repository
                    .as_ref()
                    .map(default_revset)
                    .unwrap_or_default(),
            );
        }
        if matches!(target.session.status, LoadStatus::Loaded) {
            return self.start_repository_snapshot(tab, RefreshOrigin::Focus);
        }
        if target.session.streaming() {
            return;
        }
        let label = target
            .repository
            .as_ref()
            .map(|repository| format!("Load {}", repo_label(&repository.root).1))
            .unwrap_or_else(|| match self.tabs.iter().find(|open| open.id == tab) {
                Some(Tab {
                    source: TabSource::Diff(_),
                    name,
                    ..
                }) => format!("Load {name}"),
                _ => "Load pull request".to_owned(),
            });
        let (activity_id, progress) = self.begin_activity(tab, label, true);
        let Some(target) = self.tab_mut(tab) else {
            return;
        };
        target.finish_load_activity(activity::ActivityStatus::Done, None);
        target.pending_load_activity = Some(activity_id);
        target.session.commit_progress = progress;
        target.session.selected_revision = RevisionSelection::WorkingCopy;
        target.selected_file = 0;
        // The cold load clears the graph + diff, so both views belong at the
        // top; the widgets restore from these on the next activation.
        target.sidebar_scroll_offset = 0.0;
        target.diff_scroll_offset = 0.0;
        target.session.pending_refresh = None;

        let effects = target.session.cold_load();
        self.run_effects(tab, effects)
    }

    /// Toolbar "Refresh" and the revset input's Enter: re-walk the graph
    /// without clearing what's on screen, so the switch never flashes empty.
    pub(crate) fn reload_graph(&mut self, tab: TabId, label: String) {
        let (activity_id, progress) = self.begin_activity(tab, label, true);
        let Some(target) = self.tab_mut(tab) else {
            return;
        };
        target.finish_load_activity(activity::ActivityStatus::Done, None);
        target.pending_load_activity = Some(activity_id);
        target.session.commit_progress = progress;
        let effects = target.session.load_graph(false);
        self.run_effects(tab, effects)
    }

    pub(crate) fn allocate_activity_id(&mut self) -> activity::ActivityId {
        let id = activity::ActivityId(self.next_activity_id);
        self.next_activity_id = self.next_activity_id.wrapping_add(1);
        id
    }

    /// Start an activity on `tab`'s log, returning its id and the progress
    /// handle the worker reports through. A tab that closed between the caller
    /// resolving it and here still gets a live handle — the work is already
    /// committed, it simply has no log left to show up in.
    pub(crate) fn begin_activity(
        &mut self,
        tab: TabId,
        label: impl Into<Prose>,
        determinate: bool,
    ) -> (activity::ActivityId, LoadProgress) {
        let id = self.allocate_activity_id();
        let progress = match self.tab_mut(tab) {
            Some(target) => target.activities.start(id, label, determinate),
            None => LoadProgress::default(),
        };
        (id, progress)
    }

    /// Whether a mutation of ours is running. The actor serializes them on its
    /// own thread, so this only decides what the UI shows, not what may start.
    pub(crate) fn mutation_busy(&self) -> bool {
        self.tabs
            .iter()
            .any(|tab| tab.state.session.mutation_in_flight())
    }

    /// Whether `target` resolves to one of the active draft's source commits.
    /// Resolved through the loaded graph so a [`RevisionSelection::WorkingCopy`]
    /// naming a source commit is caught too — the core-side `op_for` guard
    /// only inspects the `Commit` variant.
    pub(crate) fn draft_blocks_target(&self, target: &RevisionSelection) -> bool {
        let Some(ui) = self.active().op_draft() else {
            return false;
        };
        self.draft_source_for(target)
            .is_some_and(|source| ui.draft.is_source(&source.commit_id))
    }

    /// Resolve a selection to a draft source against the loaded graph: its
    /// commit id (for validity checks) and a short change-id label for the op
    /// bar. `None` when the row isn't in the loaded graph.
    pub(crate) fn draft_source_for(
        &self,
        selection: &RevisionSelection,
    ) -> Option<diffui_core::DraftSource> {
        let row = self.active().session.commits.find(selection)?;
        Some(diffui_core::DraftSource {
            selection: selection.clone(),
            commit_id: row.commit_id().to_owned(),
            label: row.change_id().chars().take(8).collect(),
        })
    }

    /// The selection for a commit-store row index (`@` stays `WorkingCopy` so
    /// it never leaks a stale commit id into a mutation).
    pub(crate) fn selection_at_index(&self, index: usize) -> Option<RevisionSelection> {
        if index >= self.active().session.commits.len() {
            return None;
        }
        let row = self.active().session.commits.row(index);
        Some(if row.is_working_copy() {
            RevisionSelection::WorkingCopy
        } else {
            RevisionSelection::Commit(row.commit_id().to_owned())
        })
    }

    /// Execute the active draft on `target` (click / Enter / `o`-`a`-`b`),
    /// leaving target mode. Picking a draft source is a no-op that *keeps*
    /// the draft, so a stray click can't silently do nothing-and-vanish.
    pub(crate) fn confirm_draft_on(
        &mut self,
        target: RevisionSelection,
        placement_override: Option<mutations::PlacementKind>,
    ) {
        if self.draft_blocks_target(&target) {
            return;
        }
        let Some(ui) = self.active().op_draft() else {
            return;
        };
        let previewed = placement_override.is_none_or(|placement| placement == ui.draft.placement)
            && ui.hover_spot.is_none();
        let placement = placement_override.unwrap_or(ui.draft.placement);
        let Some(op) = ui.draft.op_for(target, placement) else {
            return;
        };
        if previewed {
            self.hold_applied_preview();
        }
        self.active_mut().pop_mode(ModeKind::Draft);
        self.start_mutation_op(op)
    }

    /// Toggle a source on the active draft (space / ⌘-click) without leaving
    /// target mode: stack an extra merge parent / revision to rebase / squash
    /// source, or un-stack one that's already in. The last source can't be
    /// removed — a sourceless draft means nothing; esc is the way out. The
    /// destination still arrives via the normal confirm.
    pub(crate) fn draft_toggle_source(&mut self, selection: RevisionSelection, cx: &mut Cx) {
        // A new change has no sources to stack.
        if self
            .active()
            .op_draft()
            .is_some_and(|ui| ui.draft.kind == mutations::DraftKind::New)
        {
            return;
        }
        let Some(source) = self.draft_source_for(&selection) else {
            return;
        };
        // If the keyboard candidate just became a source it's no longer a
        // valid destination — drop it rather than leaving the markers on an
        // invalid row.
        let candidate_now_source = self
            .active_mut()
            .op_draft()
            .as_ref()
            .and_then(|ui| ui.draft.candidate)
            .and_then(|index| self.selection_at_index(index))
            .is_some_and(|candidate| candidate == selection);
        let Some(ui) = self.active_mut().op_draft_mut() else {
            return;
        };
        if let Some(position) = ui
            .draft
            .sources
            .iter()
            .position(|s| s.commit_id == source.commit_id)
        {
            if ui.draft.sources.len() == 1 {
                return;
            }
            ui.draft.sources.remove(position);
        } else {
            ui.draft.sources.push(source);
            if candidate_now_source {
                ui.draft.candidate = None;
            }
        }
        // The simulated moved set is definitionally stale once the sources
        // change — clear the wash now rather than showing the old branch
        // until the next simulation lands.
        ui.moved_highlight.clear();
        self.kick_draft_preview(cx)
    }

    /// The registry, the keymap and what was wrong with either, from the
    /// built-ins, the commands diffui ships, what `user_config` declares and
    /// what the plugins' manifests declare.
    pub(crate) fn derive_commands(
        user_config: &crate::config::UserConfig,
        plugins: &crate::plugins::Plugins,
    ) -> (std::rc::Rc<commands::Registry>, Keymap, Vec<String>) {
        let shipped: Vec<std::sync::Arc<crate::user_commands::UserCommand>> =
            crate::user_commands::parse_commands(
                std::path::Path::new("commands.toml"),
                crate::user_commands::SHIPPED,
            )
            .0
            .into_iter()
            .map(std::sync::Arc::new)
            .collect();
        let (registry, mut problems) =
            commands::Registry::build(&shipped, &user_config.commands, &plugins.rows());
        let (keymap, key_problems) = Keymap::build(&registry, &user_config.keys);
        problems.splice(0..0, plugins.problems());
        problems.splice(0..0, user_config.problems.iter().cloned());
        problems.extend(key_problems);
        for problem in &problems {
            tracing::warn!("config: {problem}");
        }
        (std::rc::Rc::new(registry), keymap, problems)
    }

    /// Say once, in a toast that stays, what of `config.toml`'s keys and
    /// commands was skipped.
    pub(crate) fn report_command_problems(&mut self, problems: &[String]) {
        let Some(first) = problems.first() else {
            return;
        };
        let more = match problems.len() {
            1 => String::new(),
            n => format!(" (and {} more; see the log)", n - 1),
        };
        self.push_sticky_toast(
            "Some keys or commands were ignored".to_owned(),
            &format!("{first}{more}"),
        );
    }

    /// Read `config.toml`'s keys and commands and the plugins folder again,
    /// rebuild what derives from them and start the plugins afresh. `Err`
    /// (and nothing changes) when the file doesn't parse.
    pub(crate) fn reload_commands(&mut self) -> Result<Vec<String>, String> {
        self.user_config = crate::config::UserConfig::reload()?;
        let mut problems = self.reload_plugins();
        // The host tables were read again with the plugins.
        problems.extend(self.remote.problems.iter().cloned());
        self.report_command_problems(&problems);
        Ok(problems)
    }

    /// A quiet toast: something a command printed, not a failure.
    pub(crate) fn push_info_toast(&mut self, title: impl Into<Prose>, text: &str) {
        self.push_error_toast(title, text);
        if let Some(toast) = self.toasts.last_mut() {
            toast.info = true;
        }
    }

    /// Float an error toast (bottom-right) for a failed operation. The
    /// activity log keeps the full record; this only makes the failure
    /// impossible to miss. Newest last, capped so a burst can't wall the UI.
    pub(crate) fn push_error_toast(&mut self, title: impl Into<Prose>, error: &str) {
        const MAX_TOASTS: usize = 4;
        const MAX_DETAIL: usize = 160;
        let mut detail: String = error
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(MAX_DETAIL)
            .collect();
        if error.len() > detail.len() {
            detail.push('…');
        }
        self.next_toast_id = self.next_toast_id.wrapping_add(1);
        self.toasts.push(Toast {
            id: self.next_toast_id,
            title: title.into(),
            detail: Prose::from_backticks(&detail),
            born: Instant::now(),
            sticky: false,
            info: false,
        });
        if self.toasts.len() > MAX_TOASTS {
            let excess = self.toasts.len() - MAX_TOASTS;
            self.toasts.drain(..excess);
        }
    }

    /// [`Self::push_error_toast`], but the toast stays up until dismissed.
    pub(crate) fn push_sticky_toast(&mut self, title: impl Into<Prose>, error: &str) {
        self.push_error_toast(title, error);
        if let Some(toast) = self.toasts.last_mut() {
            toast.sticky = true;
        }
    }

    /// Kick the debounced rebase simulation for the draft's current
    /// destination (keyboard candidate + placement, or the live drag spot).
    /// Version-guarded: a newer candidate supersedes the in-flight preview.
    pub(crate) fn kick_draft_preview(&mut self, cx: &mut Cx) {
        if self.active_mut().repository.is_none() {
            return;
        }
        if self
            .active()
            .op_draft()
            .is_some_and(|ui| ui.draft.kind == mutations::DraftKind::Parallelize)
        {
            return self.kick_parallelize_preview(cx);
        }
        // Destination from the drag spot when one is live, else the keyboard
        // candidate + placement. Resolved before borrowing the draft mutably.
        let (spot, candidate, placement, selected_merge_target) = match self.active().op_draft() {
            Some(ui) => (
                ui.hover_spot,
                ui.draft.candidate,
                ui.draft.placement,
                matches!(ui.draft.kind, mutations::DraftKind::Merge)
                    .then(|| ui.draft.sources.last())
                    .flatten()
                    .filter(|_| ui.draft.sources.len() >= 2)
                    .map(|source| source.selection.clone()),
            ),
            None => return,
        };
        // A merge with enough selected parents previews that exact set. Feed
        // its final source through the request's destination slot so the
        // shared debounce request stays destination-shaped for rebases.
        let destination = if let Some(target) = selected_merge_target.clone() {
            Some(mutations::Destination::Onto(target))
        } else {
            match spot {
                Some(revision_list::DropSpot::OnRow(index)) => self
                    .selection_at_index(index)
                    .map(mutations::Destination::Onto),
                Some(revision_list::DropSpot::Gap { above, below }) => match (
                    self.selection_at_index(below),
                    self.selection_at_index(above),
                ) {
                    (Some(parent), Some(child)) => {
                        Some(mutations::Destination::Between { parent, child })
                    }
                    _ => None,
                },
                None => candidate
                    .and_then(|index| self.selection_at_index(index))
                    .map(|target| match placement {
                        mutations::PlacementKind::Onto => mutations::Destination::Onto(target),
                        mutations::PlacementKind::After => mutations::Destination::After(target),
                        mutations::PlacementKind::Before => mutations::Destination::Before(target),
                    }),
            }
        };
        // A destination anchored on a source is invalid — resolved through
        // the graph (so a WorkingCopy anchor naming a source is caught) and
        // before the mutable draft borrow below.
        let anchor_blocked = selected_merge_target.is_none()
            && destination
                .as_ref()
                .and_then(mutations::Destination::anchor)
                .is_some_and(|anchor| self.draft_blocks_target(anchor));
        let Some(ui) = self.active_mut().op_draft_mut() else {
            return;
        };
        // The Idle paths must also drop any parked request: they don't bump
        // the version, so a still-running debounce timer would otherwise
        // pick the stale request up and revive a destination the user left.
        let Some(destination) = destination else {
            ui.preview = DraftPreviewState::Idle;
            ui.preview_request = None;
            ui.graph = None;
            return;
        };
        if anchor_blocked {
            ui.preview = DraftPreviewState::Idle;
            ui.preview_request = None;
            ui.graph = None;
            return;
        }
        let mut sources: Vec<RevisionSelection> = ui
            .draft
            .sources
            .iter()
            .map(|s| s.selection.clone())
            .collect();
        if selected_merge_target.is_some() {
            let _ = sources.pop();
        }
        ui.preview = DraftPreviewState::Loading;
        ui.preview_request = Some(Box::new(crate::PreviewRequest {
            kind: ui.draft.kind,
            sources,
            destination,
            selection: ui.draft.selection.clone(),
        }));
        self.arm_draft_preview(cx);
    }

    /// Run the parked simulation once candidate hops pause, so rapid j/j/j
    /// hops expire without touching the backend.
    pub(crate) fn arm_draft_preview(&mut self, cx: &mut Cx) {
        let Some(tab) = self.active_tab_id() else {
            return;
        };
        self.active_mut()
            .preview_debounce
            .arm(Duration::from_millis(250), cx, move |this, _| {
                if this.is_active(tab) {
                    this.run_parked_preview();
                }
            });
    }

    /// Send `pending` to the repository actor.
    ///
    /// The actor is single-threaded, so mutations serialize there — the
    /// frontend queue that used to keep them from contending on jj's
    /// working-copy lock is gone. What is left here is the immutable
    /// pre-flight: an op whose known targets are marked immutable in the
    /// loaded graph raises the confirmation dialog instead of dispatching
    /// (unless the dialog's accept already armed the override).
    pub(crate) fn run_mutation(&mut self, pending: PendingMutation) {
        // Every mutation's row shows its jj command, with
        // `--ignore-immutable` once the confirmation turned the guards off.
        let Some(state) = self.tab_mut(pending.tab_id) else {
            return;
        };
        let command = crate::plan::op_command(state, &pending.op, pending.allow_immutable);
        state.activities.set_command(pending.activity_id, command);
        if !pending.allow_immutable {
            let immutable = state.immutable_op_targets(&pending.op);
            if !immutable.is_empty() {
                return self.confirm_immutable(pending, &immutable, false);
            }
        }
        let tab = pending.tab_id;
        // One mutation slot per tab, so the second has to wait for the first to
        // report rather than overwrite it — an overwritten slot means nobody
        // owns the first completion, and its activity row spins forever. The
        // actor serializes the work either way; this is what keeps the queued
        // one visible, which is what the activity log shows.
        if self
            .tab_mut(tab)
            .is_some_and(|state| state.jobs.mutation().is_some())
        {
            if let Some(log) = self.activity_log_for(tab) {
                log.set_status(pending.activity_id, activity::ActivityStatus::Queued);
            }
            if let Some(state) = self.tab_mut(tab) {
                state.queued_mutations.push_back(pending);
            }
            return;
        }
        self.dispatch_mutation(pending)
    }

    /// Send `pending` now. The caller has already established that the tab's
    /// mutation slot is free.
    fn dispatch_mutation(&mut self, pending: PendingMutation) {
        let tab = pending.tab_id;
        if let Some(log) = self.activity_log_for(tab) {
            log.set_status(pending.activity_id, activity::ActivityStatus::Running);
        }
        let Some(state) = self.tab_mut(tab) else {
            return;
        };
        let (job, effects) = state
            .session
            .mutate(pending.op.clone(), pending.allow_immutable);
        // The projection owns the job; the frontend keeps its twin so the
        // activity row and an immutable retry can find their way back to the op
        // that started them.
        state.jobs.issue(job, Pending::Mutation(pending));
        self.run_effects(tab, effects)
    }

    /// Open `label`'s activity row on `tab` for `op`, which a confirmation
    /// will hold before it runs.
    pub(crate) fn begin_mutation(
        &mut self,
        tab: TabId,
        label: impl Into<Prose>,
        op: mutations::MutationOp,
    ) -> PendingMutation {
        let (activity_id, _) = self.begin_activity(tab, label, false);
        PendingMutation {
            op,
            tab_id: tab,
            activity_id,
            allow_immutable: false,
        }
    }

    /// Hold `dialog`'s mutation behind it. Its row waits as queued meanwhile:
    /// accepting runs it, cancelling resolves the row. Stacking rather than
    /// replacing: a second guarded mutation raised while a dialog is open (a
    /// background tab's op being refused) waits under it and surfaces when
    /// that one resolves, instead of taking over the buttons the user was
    /// about to press.
    pub(crate) fn ask(&mut self, dialog: ConfirmDialog) {
        if let crate::Held::Mutation(pending) = &dialog.pending
            && let Some(log) = self.activity_log_for(pending.tab_id)
        {
            log.set_status(pending.activity_id, activity::ActivityStatus::Queued);
        }
        self.push_mode(Mode::Confirm(dialog));
    }

    /// Park `pending` behind the immutable-rewrite confirmation dialog, its
    /// override armed for the accept. `after_rejection` marks the fallback
    /// path — the backend already refused once (a computed-set member was
    /// immutable), so the wording says what *would also* be rewritten.
    fn confirm_immutable(
        &mut self,
        mut pending: PendingMutation,
        targets: &[String],
        after_rejection: bool,
    ) {
        use mutations::MutationOp;
        pending.allow_immutable = true;

        let (verb, confirm_label) = match &pending.op {
            MutationOp::Describe { .. } => ("Describe", "Rewrite anyway"),
            MutationOp::Abandon { .. } => ("Abandon", "Abandon anyway"),
            MutationOp::Edit { .. } => ("Edit", "Edit anyway"),
            MutationOp::Squash { .. } => ("Squash", "Rewrite anyway"),
            MutationOp::Absorb { .. } => ("Absorb from", "Rewrite anyway"),
            _ => ("Rewrite", "Rewrite anyway"),
        };
        let (noun, verb_be) = if targets.len() == 1 {
            ("revision", "is")
        } else {
            ("revisions", "are")
        };
        let mut names = Prose::new();
        for (index, target) in targets.iter().enumerate() {
            if index > 0 {
                names = names.text(", ");
            }
            names = names.rev(target);
        }
        let mut body = if after_rejection {
            Prose::from("This would also rewrite ")
                .then(names)
                .text(format!(", which {verb_be} immutable"))
        } else {
            names.text(format!(" {verb_be} immutable"))
        };
        body = body.text(" (usually pushed or shared).");
        if matches!(pending.op, MutationOp::Edit { .. }) {
            body = body.text(" Your edits go into a new change on top of it.");
        }
        self.ask(ConfirmDialog {
            title: format!("{verb} immutable {noun}?").into(),
            body,
            confirm_label: confirm_label.to_owned(),
            look: Default::default(),
            pending: crate::Held::Mutation(pending),
        });
    }

    /// The actor refused to undo a push until the user says so. Undoing one
    /// rolls back only this repository's record of the remote; the remote
    /// keeps the commits, which is what the copy has to say.
    fn confirm_push_undo(&mut self, mut pending: PendingMutation, summary: &str) {
        pending.allow_immutable = true;
        self.ask(ConfirmDialog {
            title: "Undo a push?".into(),
            body: push_undo_body(summary),
            confirm_label: "Undo anyway".to_owned(),
            look: Default::default(),
            pending: crate::Held::Mutation(pending),
        });
    }

    /// The activity log for `tab_id`, or `None` if the tab has since closed.
    pub(crate) fn activity_log_for(&mut self, tab_id: TabId) -> Option<&mut activity::ActivityLog> {
        self.tab_mut(tab_id).map(|target| &mut target.activities)
    }

    /// Toolbar "Fetch": fetch the given target (all remotes / one branch),
    /// surfaced as an activity whose expanded output shows the remote messages.
    /// The actor runs it inside the same working-copy lock every other write
    /// takes, so it can no longer overlap a mutation.
    pub(crate) fn start_fetch(&mut self, target: FetchTarget) {
        if let Some(tab) = self.active_tab_id() {
            self.start_fetch_on(tab, target);
        }
    }

    /// [`Self::start_fetch`] on `tab`, whichever tab is on screen.
    pub(crate) fn start_fetch_on(&mut self, tab: TabId, target: FetchTarget) {
        if !self
            .tab(tab)
            .is_some_and(|state| state.session.capabilities.fetch)
        {
            return;
        }
        self.pop_mode(ModeKind::Menu);
        let label = match &target {
            FetchTarget::Default => Prose::from("Fetching"),
            FetchTarget::AllRemotes => Prose::from("Fetching all remotes"),
            FetchTarget::RemoteBranch { remote, branch } => {
                Prose::from("Fetching ").code(format!("{remote}/{branch}"))
            }
        };
        let (activity_id, _) = self.begin_activity(tab, label, true);
        let command = crate::plan::fetch_command(self, &target);
        if let Some(log) = self.activity_log_for(tab) {
            log.set_command(activity_id, command);
        }
        let Some(state) = self.tab_mut(tab) else {
            return;
        };
        let (job, effects) = state.session.fetch(target.clone());
        state.jobs.issue(job, Pending::Fetch(activity_id, target));
        self.run_effects(tab, effects)
    }

    /// Toolbar "Undo": revert the latest meaningful operation. Routed through
    /// the mutation path like everything else, so it gets the
    /// snapshot-before-mutate discipline and the same activity treatment.
    pub(crate) fn start_undo(&mut self) {
        if !self.active().session.capabilities.mutate {
            return;
        }
        self.start_mutation_op(mutations::MutationOp::Undo { operation_id: None })
    }

    /// Toolbar "Redo": re-apply what the latest undo took back (`jj redo`).
    pub(crate) fn start_redo(&mut self) {
        if !self.active().session.capabilities.mutate {
            return;
        }
        self.start_mutation_op(mutations::MutationOp::Redo)
    }

    /// The revset preset menu entries as `(label, expression)`: the active
    /// repo's "Default" (its `revsets.log`) first when there is one, then the
    /// built-in presets. The default is read from the [`TabState::default_revset`]
    /// cache, so building the menu never touches the config files.
    pub(crate) fn revset_menu_entries(&self) -> Vec<(String, String)> {
        let tab = self.active();
        let presets = revset_presets(tab.repository.as_ref().map(|r| r.vcs));
        let mut entries = Vec::with_capacity(presets.len() + 1);
        if !tab.default_revset().is_empty() {
            entries.push(("Default".to_owned(), tab.default_revset().to_owned()));
        }
        entries.extend(presets);
        entries
    }

    /// Re-evaluate the log against the tab's current revset (Enter in the
    /// revset input, or a preset pick), persisting the filter for this repo.
    ///
    /// Double-buffered: the current graph stays on screen the whole time and is
    /// replaced in one shot when the new walk is ready, so switching revsets
    /// doesn't flash an empty sidebar. The selection is kept (it just won't be
    /// highlighted if it falls outside the new set).
    pub(crate) fn evaluate_revset(&mut self) {
        let Some(tab) = self.active_tab_id() else {
            return;
        };
        if !self.active().session.capabilities.graph {
            return;
        }
        self.pop_mode(ModeKind::Menu);
        // Persist the new filter (debounced) for this repo.
        self.mark_geometry_dirty();
        let shown = self.active().session.revset.trim();
        let label = if shown.is_empty() {
            "Evaluate revset: all()".to_owned()
        } else {
            format!("Evaluate revset: {shown}")
        };
        self.reload_graph(tab, label)
    }

    /// Mark the persisted session (window geometry, sidebar width, open tabs)
    /// as changed, arming the debounce timer the subscription runs while a save
    /// is pending.
    pub(crate) fn mark_geometry_dirty(&mut self) {
        self.geometry_dirty_since = Some(Instant::now());
    }

    /// Record `root` as the most-recently-opened repository (deduped, newest
    /// first, capped). Surfaced by the open dialog's quick-pick list.
    pub(crate) fn push_recent_repo(&mut self, root: &std::path::Path) {
        self.push_recent_key(root.to_string_lossy().into_owned());
    }

    /// [`Self::push_recent_repo`] by a tab's key: a root, or `host:root`.
    pub(crate) fn push_recent_key(&mut self, key: String) {
        self.recent_repos.retain(|existing| existing != &key);
        self.recent_repos.insert(0, key);
        self.recent_repos.truncate(RECENT_REPOS_MAX);
    }

    /// Snapshot the current geometry + sidebar width into the persisted form.
    pub(crate) fn current_window_state(&self) -> WindowState {
        let mut layouts = self.repo_layouts.clone();
        for tab in &self.tabs {
            layouts.remember(tab);
        }
        // Closed repositories are remembered as long as the recents offer them.
        layouts.retain(|root| {
            self.recent_repos.iter().any(|recent| recent == root)
                || self
                    .tabs
                    .iter()
                    .any(|tab| tab.key().as_deref() == Some(root))
        });
        WindowState {
            width: Some(self.restored_window_size.width),
            height: Some(self.restored_window_size.height),
            x: self.window_position.map(|p| p.x),
            y: self.window_position.map(|p| p.y),
            mode: self.window_mode,
            display: self.window_display.clone(),
            sidebar_width: Some(self.sidebar_width),
            file_nav_width: Some(self.file_nav_width),
            diff_wrap: Some(self.diff_wrap),
            diff_split: Some(self.diff_split),
            commit_details_collapsed: Some(self.commit_details_collapsed),
            markdown_raw: Some(self.text_views.markdown_raw),
            messages_rendered: Some(self.text_views.messages_rendered),
            // GitHub-PR tabs are session-only (no local root to restore from),
            // so they drop out of the persisted set here.
            open_repos: self.tabs.iter().filter_map(Tab::key).collect(),
            active_repo: self.tabs.get(self.active).and_then(Tab::key),
            revsets: layouts.revsets,
            history_panel_collapsed: layouts.history_panel_collapsed,
            files_panel_collapsed: layouts.files_panel_collapsed,
            recent_repos: self.recent_repos.clone(),
        }
    }

    pub(crate) fn resolved_theme(&self) -> ResolvedTheme {
        self.selected_theme.active(self.system_theme)
    }

    /// What a pane draws in under `theme`: the configured UI and mono fonts.
    pub(crate) fn look(&self, theme: crate::theme::ThemeSpec) -> crate::ui::Look {
        crate::ui::Look::new(theme, self.config.ui_font, self.config.mono_font)
    }
}

/// What undoing the push named `summary` does, for its confirm dialog.
pub(crate) fn push_undo_body(summary: &str) -> Prose {
    Prose::from(format!(
        "Undoing \u{201c}{summary}\u{201d} rolls back only this repository's record of the \
         remote. The remote keeps the pushed commits, so pushing these bookmarks again fails \
         until you fetch, which can leave them conflicted."
    ))
}

impl TabState {
    /// The short display labels of `op`'s rewrite targets that the loaded graph
    /// marks immutable.
    ///
    /// The target set comes from [`diffui_core::rewritten_targets`], the same
    /// list the actor's guard reads, so the dialog can't name a different set
    /// from the one that will actually be refused. Only rows the UI directly
    /// addresses are caught here — computed sets (a rebase's descendants, an
    /// insert-after target's other children, a parent-squash's destination)
    /// stay the backend guard's job, whose typed rejection re-raises the same
    /// dialog after the fact.
    pub(crate) fn immutable_op_targets(&self, op: &mutations::MutationOp) -> Vec<String> {
        let session = &self.session;
        let targets = diffui_core::rewritten_targets(
            op,
            &session.selected_revision,
            session.root_commit_id.as_deref(),
        );
        let mut labels: Vec<String> = Vec::new();
        for selection in &targets {
            if let Some(row) = session.commits.find(selection)
                && row.is_immutable()
            {
                let label = self.revision_short_label(selection);
                if !labels.contains(&label) {
                    labels.push(label);
                }
            }
        }
        labels
    }

    /// [`Self::revision_short_label`] as an id in prose, or plain words when
    /// the revision isn't in the graph.
    pub(crate) fn revision_prose(&self, selection: &RevisionSelection) -> Prose {
        let label = self.revision_short_label(selection);
        match (self.session.commits.find(selection), selection) {
            (None, RevisionSelection::WorkingCopy) => Prose::from(label),
            _ => Prose::new().rev(label),
        }
    }

    /// Short display name for a revision, matching the sidebar: unique
    /// change-id prefix (min 8 chars), `/N`-suffixed for divergent/hidden
    /// copies, falling back to a commit-id prefix for rows not in the graph.
    pub(crate) fn revision_short_label(&self, selection: &RevisionSelection) -> String {
        match (self.session.commits.find(selection), selection) {
            (Some(row), _) => {
                let len = row.shortest_change_id_len().unwrap_or(8).max(8);
                let mut id: String = row.change_id().chars().take(len).collect();
                if let Some(offset) = row.change_offset() {
                    id.push('/');
                    id.push_str(&offset.to_string());
                }
                id
            }
            (None, RevisionSelection::WorkingCopy) => "the working copy".to_owned(),
            (None, RevisionSelection::Commit(hex)) => hex.chars().take(12).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::Context;
    use crate::modes::{Mode, ModeKind};
    use crate::tabs::tests::{app, push_tab};
    use diffui_core::commit_search::CommitHit;

    #[test]
    fn a_cancelled_stack_read_says_so_in_the_preview() {
        crate::tabs::tests::with_cx(|cx| {
            let mut ui = app();
            let tab = push_tab(&mut ui, "/tmp/forge-cancelled");
            let serial = crate::forge_dialog::stack_tests::open_preview(&mut ui, tab);
            let job = ui.tab_mut(tab).unwrap().session.next_job();
            let query = crate::forge_dialog::ForgeQuery::Stack(serial);
            ui.cancel_own_job(tab, job, Pending::Forge(query), cx);
            let dialog = ui.stack_dialog().expect("the preview stays open");
            assert!(
                dialog
                    .problem
                    .as_deref()
                    .is_some_and(|problem| problem.contains("canceled")),
                "{:?}",
                dialog.problem
            );
            assert!(dialog.blocked().is_some(), "nothing to confirm");
        });
    }

    #[test]
    fn dragging_history_to_its_minimum_collapses_and_keeps_its_width() {
        crate::tabs::tests::with_cx(|cx| {
            let mut ui = app();
            ui.sidebar_min_width = 220.0;
            ui.sidebar_width = 340.0;

            ui.act(cx, |ui, _| ui.on_sidebar_width_changed(220.0));

            assert!(ui.active().history_panel_collapsed);
            assert_eq!(ui.sidebar_width, 340.0);

            // The same drag, back out past the minimum: the pane returns.
            ui.act(cx, |ui, _| ui.on_sidebar_width_changed(300.0));
            assert!(!ui.active().history_panel_collapsed);
            assert_eq!(ui.sidebar_width, 300.0);
        });
    }

    #[test]
    fn changed_files_resize_and_minimum_collapse_keep_the_last_width() {
        crate::tabs::tests::with_cx(|cx| {
            let mut ui = app();
            ui.sidebar_width = 340.0;
            ui.file_nav_width = diff_panel::DEFAULT_FILE_NAV_WIDTH;
            let prefix = ui.sidebar_width + 1.0;

            ui.act(cx, |ui, _| {
                ui.on_changed_files_width_changed(prefix + 280.0)
            });
            assert_eq!(ui.file_nav_width, 280.0);
            assert!(!ui.active().files_panel_collapsed);

            ui.act(cx, |ui, _| {
                ui.on_changed_files_width_changed(prefix + diff_panel::MIN_FILE_NAV_WIDTH)
            });
            assert!(ui.active().files_panel_collapsed);
            assert_eq!(ui.file_nav_width, 280.0);
        });
    }

    /// Closing a tab keeps its revset and panels for when it reopens from
    /// the recents.
    #[test]
    fn a_closed_repository_keeps_its_layout() {
        crate::tabs::tests::with_cx(|cx| {
            let mut ui = app();
            let first = push_tab(&mut ui, "/tmp/first");
            push_tab(&mut ui, "/tmp/second");
            ui.recent_repos = vec!["/tmp/first".to_owned(), "/tmp/second".to_owned()];
            let state = ui.tab_mut(first).unwrap();
            state.session.revset = "mine()".to_owned();
            state.files_panel_collapsed = true;

            ui.close_tab(first, cx);
            let saved = ui.current_window_state();

            assert_eq!(saved.open_repos, vec!["/tmp/second".to_owned()]);
            assert_eq!(
                saved.revsets.get("/tmp/first").map(String::as_str),
                Some("mine()")
            );
            assert_eq!(saved.files_panel_collapsed.get("/tmp/first"), Some(&true));
            let reopened = ui
                .repo_layouts
                .tab_state(crate::tabs::tests::repository("/tmp/first"));
            assert_eq!(reopened.session.revset, "mine()");
            assert!(reopened.files_panel_collapsed);
        });
    }

    #[test]
    fn window_state_keeps_each_repositories_panel_visibility() {
        crate::tabs::tests::with_cx(|_| {
            let mut ui = app();
            push_tab(&mut ui, "/tmp/first");
            push_tab(&mut ui, "/tmp/second");
            ui.tabs[0].state.history_panel_collapsed = true;
            ui.tabs[1].state.files_panel_collapsed = true;

            let saved = ui.current_window_state();

            assert_eq!(saved.history_panel_collapsed.get("/tmp/first"), Some(&true));
            assert_eq!(saved.files_panel_collapsed.get("/tmp/first"), Some(&false));
            assert_eq!(
                saved.history_panel_collapsed.get("/tmp/second"),
                Some(&false)
            );
            assert_eq!(saved.files_panel_collapsed.get("/tmp/second"), Some(&true));
        });
    }

    fn press(ui: &mut Diffui, chord: &str, cx: &mut crate::Cx) {
        let chord = Chord::parse(chord).expect("a parsable chord");
        let id = ui
            .resolve_chord(ui.key_context(), &chord, false)
            .unwrap_or_else(|| panic!("{chord:?} is bound to nothing"));
        ui.run_command(&id, CommandArg::None, cx);
    }

    fn summary(change: &str, commit: &str, description: &str) -> diffui_core::CommitSummary {
        diffui_core::CommitSummary {
            change_id: change.to_owned(),
            commit_id: commit.to_owned(),
            shortest_change_id_len: Some(1),
            description: description.to_owned(),
            author: "Ann".to_owned(),
            author_timestamp: None,
            has_description: true,
            is_empty: None,
            has_conflict: false,
            is_divergent: false,
            is_hidden: false,
            change_offset: None,
            is_working_copy: false,
            is_immutable: false,
            on_trunk: false,
            bookmarks: Vec::new(),
            parent_ids: Vec::new(),
        }
    }

    fn hit(change: &str, commit: &str, description: &str, score: u16) -> CommitHit {
        CommitHit {
            change_id: change.to_owned(),
            commit_id: commit.to_owned(),
            shortest_change_id_len: Some(2),
            change_offset: None,
            description: description.to_owned(),
            author: "Bo".to_owned(),
            score,
            in_log: false,
        }
    }

    fn search_job(ui: &Diffui, tab: TabId) -> Option<diffui_core::JobId> {
        ui.tab(tab)?
            .jobs
            .find(|pending| matches!(pending, Pending::CommitSearch(_)))
    }

    fn found(
        ui: &mut Diffui,
        tab: TabId,
        job: diffui_core::JobId,
        hits: Vec<CommitHit>,
        cx: &mut Cx,
    ) {
        let repo = ui.tabs[0].repo_id().expect("a repo tab has an id");
        let payload = diffui_core::Payload::CommitsFound { job, hits };
        ui.act(cx, |ui, cx| {
            ui.on_repo_event(diffui_core::Event::new(repo, payload), cx)
        });
        assert!(search_job(ui, tab).is_none(), "the search is settled");
    }

    /// ⏎ in `:` mode lists the loaded rows' hits at once and searches all
    /// history behind them. A hit the graph hasn't loaded merges in, the
    /// highlight stays put, and opening it shows its diff and says it's
    /// outside the log. An edited query's search never lands.
    #[test]
    fn enter_in_revision_mode_finds_and_opens_an_unloaded_commit() {
        crate::tabs::tests::with_cx(|cx| {
            let mut ui = app();
            let tab = push_tab(&mut ui, "/tmp/history-search");
            let state = ui.tab_mut(tab).unwrap();
            state.session.capabilities.graph = true;
            let mut builder = diffui_core::CommitStoreBuilder::with_capacity(1);
            builder.push(summary("kkkkkkkk", "aaaaaaaaaaaa", "parser loaded"));
            state.session.commits = builder.finish();
            ui.perform(Action::OpenPalette, cx);

            // An older query's search is cancelled by the edit and drops.
            ui.act(cx, |ui, cx| {
                ui.palette_on_query_changed(":pars".to_owned(), cx)
            });
            ui.palette_submit(cx);
            let stale = search_job(&ui, tab).expect("⏎ searches all history");
            ui.act(cx, |ui, cx| {
                ui.palette_on_query_changed(":parser".to_owned(), cx)
            });
            assert!(search_job(&ui, tab).is_none(), "the edit cancels it");
            let repo = ui.tabs[0].repo_id().unwrap();
            let late = diffui_core::Payload::CommitsFound {
                job: stale,
                hits: vec![hit("zzzzzzzz", "ffffffffffff", "parser stale", 900)],
            };
            ui.act(cx, |ui, cx| {
                ui.on_repo_event(diffui_core::Event::new(repo, late), cx)
            });

            ui.palette_submit(cx);
            let job = search_job(&ui, tab).expect("⏎ searches all history");
            let column = ui.palette().and_then(|state| state.top()).unwrap();
            assert_eq!(column.history, Some(job));
            assert_eq!(column.matches.len(), 1, "the loaded row answers at once");
            assert!(column.matches.iter().all(|row| row.found.is_none()));

            // The loaded commit again, and one the graph doesn't hold, ranked
            // above it.
            found(
                &mut ui,
                tab,
                job,
                vec![
                    hit("mmmmmmmm", "bbbbbbbbbbbb", "parser deep", 900),
                    hit("kkkkkkkk", "aaaaaaaaaaaa", "parser loaded", 10),
                ],
                cx,
            );
            let column = ui.palette().and_then(|state| state.top()).unwrap();
            assert_eq!(column.history, None);
            let rows: Vec<(&str, bool)> = column
                .matches
                .iter()
                .filter_map(|row| match &row.item {
                    ResultRef::Commit { commit, .. } => {
                        Some((commit.as_str(), row.found.is_some()))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(rows, [("bbbbbbbbbbbb", true), ("aaaaaaaaaaaa", false)]);
            assert_eq!(column.selected, 1, "the highlight stays on its row");

            ui.palette_on_select_index(0, 0);
            ui.palette_accept_current(cx);
            assert!(ui.palette().is_none());
            let opened = RevisionSelection::Commit("bbbbbbbbbbbb".to_owned());
            assert_eq!(ui.active().session.diff_pending(), Some(&opened));
            assert!(ui.toasts.iter().any(|toast| toast.info));
        });
    }

    /// Matching is debounced, so between a keystroke and its recompute the
    /// visible rows belong to a query the user has already typed past.
    /// Accepting has to run what the query names, not what the stale list left
    /// highlighted.
    #[test]
    fn accepting_a_dirty_palette_runs_what_the_query_names() {
        crate::tabs::tests::with_cx(|cx| {
            let mut ui = app();
            // The palette only renders with a repository open, so it only stays
            // open with one — see `prune_stale_modes`.
            push_tab(&mut ui, "/tmp/repo");
            ui.perform(Action::OpenPalette, cx);
            let stale = ui
                .palette()
                .and_then(|state| state.top())
                .and_then(|column| column.matches.first())
                .map(|m| m.item.clone())
                .expect("the empty query lists the root commands");
            assert!(
                !matches!(&stale, ResultRef::Command(id) if *id == "theme.contrast"),
                "the stale highlight must differ from the answer, or the test proves nothing"
            );

            ui.act(cx, |ui, cx| {
                ui.palette_on_query_changed(">high contrast".to_owned(), cx)
            });
            assert!(
                ui.palette()
                    .and_then(|state| state.top())
                    .is_some_and(|column| column.dirty),
                "the debounced recompute has not run yet"
            );

            ui.palette_accept_current(cx);
            assert_eq!(ui.selected_theme, ThemePreference::HighContrast);
            assert!(ui.palette().is_none(), "accepting closes the palette");
        });
    }

    /// A replaced document leaves the find bar's matches indexing text that
    /// is gone. The repaint the projection already asks for is the signal to
    /// recompute them; they used to stay stale until the next keystroke.
    #[test]
    fn a_replaced_document_recomputes_find_matches() {
        crate::tabs::tests::with_cx(|cx| {
            use crate::diff_view::FindMatch;
            use crate::find::FindState;
            use crate::modes::TabMode;
            use diffui_core::{
                DiffDocument, DiffFile, DiffFileStatus, DiffHunkView, DiffLine, DiffLineKind,
            };

            let document = |lines: &[&str]| DiffDocument {
                files: vec![DiffFile {
                    path: "f.rs".to_owned(),
                    old_path: None,
                    status: DiffFileStatus::Modified,
                    additions: 0,
                    deletions: 0,
                    hunks: vec![DiffHunkView {
                        header: "@@".to_owned(),
                        lines: lines
                            .iter()
                            .map(|content| DiffLine {
                                kind: DiffLineKind::Context,
                                old_line: None,
                                new_line: None,
                                content: (*content).to_owned(),
                                syntax: Vec::new(),
                                emphasis: Vec::new(),
                            })
                            .collect(),
                    }],
                    collapsed: None,
                    blob: None,
                    mode_change: None,
                }],
                total_additions: 0,
                total_deletions: 0,
                range: None,
            };

            let mut ui = app();
            let tab = push_tab(&mut ui, "/tmp/repo");
            ui.active_mut().push_mode(TabMode::Find(FindState {
                query: "needle".to_owned(),
                // Matches against the document being replaced: they point at a
                // file that isn't even in the incoming one.
                matches: vec![FindMatch {
                    file_index: 9,
                    hunk_index: 9,
                    line_index: 9,
                    byte_start: 0,
                    byte_end: 6,
                }],
                active: Some(0),
                ..FindState::default()
            }));

            let revision = RevisionSelection::Commit("abc".to_owned());
            let effects = ui.tab_mut(tab).unwrap().session.load_diff(revision.clone());
            let job = match effects.first() {
                Some(diffui_core::Effect::Send(diffui_core::Command::LoadDiff { job, .. })) => *job,
                other => panic!("expected a diff load, got {other:?}"),
            };
            let repo = ui.tabs[0].repo_id().expect("a repo tab has an id");
            ui.act(cx, |ui, cx| {
                ui.on_repo_event(
                    diffui_core::Event::new(
                        repo,
                        diffui_core::Payload::DiffLoaded {
                            job,
                            revision,
                            document: document(&["no hits here", "a needle and a needle"]),
                            details: None,
                        },
                    ),
                    cx,
                )
            });

            let state = ui.active().find().expect("the find bar is still open");
            assert_eq!(
                state
                    .matches
                    .iter()
                    .map(|m| (m.line_index, m.byte_start))
                    .collect::<Vec<_>>(),
                vec![(1, 2), (1, 15)],
                "matches must index the document that just landed"
            );
            assert_eq!(state.active, Some(0));
        });
    }

    /// A backwards-move check that errors can't say the move is safe, so the
    /// move (and its push) doesn't run and no confirmation pretends it can.
    #[test]
    fn a_failed_backwards_check_refuses_the_move_and_push() {
        crate::tabs::tests::with_cx(|_| {
            let mut ui = app();
            let tab = push_tab(&mut ui, "/tmp/repo");
            let (activity_id, _) = ui.begin_activity(tab, "Move main + push", false);
            let pending = PendingMutation {
                op: mutations::MutationOp::MoveBookmark {
                    name: "main".to_owned(),
                    to: RevisionSelection::WorkingCopy,
                    push_remote: Some("origin".to_owned()),
                },
                tab_id: tab,
                activity_id,
                allow_immutable: false,
            };

            ui.apply_bookmark_check(tab, pending, Err("index unavailable".to_owned()));

            let state = ui.tab_mut(tab).unwrap();
            assert!(state.jobs.mutation().is_none(), "nothing was sent");
            assert!(state.queued_mutations.is_empty(), "nothing was queued");
            assert!(ui.confirm().is_none());
            assert!(!ui.active().activities.any_running());
        });
    }

    /// A watcher edit that moves `@` re-lists a source view browsing it; one
    /// that changes nothing doesn't.
    #[test]
    fn the_source_view_on_the_working_copy_follows_edits() {
        crate::tabs::tests::with_cx(|cx| {
            let mut relists = |known: &str, landed: &str| {
                let mut ui = app();
                let tab = push_tab(&mut ui, "/tmp/repo");
                let repo = ui.tabs[0].repo_id().unwrap();
                let state = ui.tab_mut(tab).unwrap();
                state.session.capabilities.graph = true;
                state.session.capabilities.browse = true;
                state.session.repository_snapshot = Some(diffui_core::RepositorySnapshot {
                    fingerprint: known.to_owned(),
                    ..Default::default()
                });
                state.main_view = MainView::Source;
                state.source.revision = Some(RevisionSelection::WorkingCopy);
                let job = match state.session.snapshot(RefreshOrigin::Watcher).as_slice() {
                    [diffui_core::Effect::Send(diffui_core::Command::Snapshot { job, .. })] => *job,
                    other => panic!("a snapshot: {other:?}"),
                };
                ui.on_repo_event(
                    diffui_core::Event::new(
                        repo,
                        diffui_core::Payload::SnapshotDone {
                            job,
                            origin: RefreshOrigin::Watcher,
                            snapshot: diffui_core::RepositorySnapshot {
                                fingerprint: landed.to_owned(),
                                ..Default::default()
                            },
                            warnings: Vec::new(),
                            disk: Default::default(),
                        },
                    ),
                    cx,
                );
                ui.tab(tab)
                    .unwrap()
                    .jobs
                    .find(|pending| matches!(pending, Pending::Tree(_)))
                    .is_some()
            };
            assert!(relists("op-1", "op-2"), "the edit re-lists the tree");
            assert!(!relists("op-1", "op-1"), "nothing moved, nothing re-listed");
        });
    }

    /// Closing a tab takes its pending confirmation with it: the accept would
    /// have nothing to run.
    #[test]
    fn a_confirmation_closes_with_its_tab() {
        crate::tabs::tests::with_cx(|cx| {
            let mut ui = app();
            push_tab(&mut ui, "/tmp/first");
            let second = push_tab(&mut ui, "/tmp/second");
            let (activity_id, _) = ui.begin_activity(second, "Abandon", false);
            ui.push_mode(Mode::Confirm(crate::ConfirmDialog {
                title: "Abandon?".into(),
                body: Prose::new(),
                confirm_label: "Abandon".to_owned(),
                look: Default::default(),
                pending: crate::Held::Mutation(PendingMutation {
                    op: mutations::MutationOp::Abandon {
                        targets: vec![RevisionSelection::WorkingCopy],
                    },
                    tab_id: second,
                    activity_id,
                    allow_immutable: false,
                }),
            }));

            ui.act(cx, |ui, cx| ui.close_tab(second, cx));

            assert!(ui.confirm().is_none());
        });
    }

    /// A detail copy whose header read failed still copies: what the graph
    /// knows, rather than nothing.
    #[test]
    fn a_failed_detail_copy_copies_what_the_graph_knows() {
        crate::tabs::tests::with_cx(|cx| {
            let mut ui = app();
            let tab = push_tab(&mut ui, "/tmp/repo");
            let state = ui.tab_mut(tab).unwrap();
            let job = state.session.next_job();
            state.jobs.issue(
                job,
                Pending::DetailCopy(crate::DetailField::Author, "Ann <ann@x>".to_owned()),
            );
            let repo = ui.tabs[0].repo_id().unwrap();
            ui.on_repo_event(
                diffui_core::Event::new(
                    repo,
                    diffui_core::Payload::Failed {
                        job,
                        error: diffui_core::RepoError::Other("gone".to_owned()),
                    },
                ),
                cx,
            );
            assert!(!ui.tab(tab).unwrap().jobs.owns(job));
            let copied = cx.read_from_clipboard().and_then(|item| item.text());
            assert_eq!(copied.as_deref(), Some("Ann <ann@x>"));
        });
    }

    /// A typed `--allow-backwards` is the user's answer to the confirmation,
    /// so the move runs without the check; without it, the check comes first.
    #[test]
    fn allow_backwards_skips_the_backwards_check() {
        crate::tabs::tests::with_cx(|_| {
            let mut ui = app();
            let tab = push_tab(&mut ui, "/tmp/repo");
            ui.tab_mut(tab).unwrap().session.capabilities.mutate = true;
            let op = || mutations::MutationOp::MoveBookmark {
                name: "main".to_owned(),
                to: RevisionSelection::Commit("abc".to_owned()),
                push_remote: None,
            };

            ui.start_mutation_on(tab, op(), false, false);
            let check = |pending: &Pending| matches!(pending, Pending::BookmarkCheck(_));
            let state = ui.tab_mut(tab).unwrap();
            assert!(state.jobs.find(check).is_some());
            assert!(state.jobs.mutation().is_none());
            state.jobs.take_where(check);

            ui.start_mutation_on(tab, op(), true, false);
            let state = ui.tab_mut(tab).unwrap();
            assert!(state.jobs.find(check).is_none());
            assert!(
                state.jobs.mutation().is_some(),
                "the move runs straight away"
            );
        });
    }

    #[test]
    fn a_confirmation_swallows_every_key_but_its_own() {
        let mut ui = app();
        ui.push_mode(Mode::Confirm(ConfirmDialog {
            title: "Rewrite?".into(),
            body: Prose::new(),
            confirm_label: "Rewrite anyway".to_owned(),
            look: Default::default(),
            pending: crate::Held::Mutation(PendingMutation {
                op: mutations::MutationOp::Undo { operation_id: None },
                tab_id: TabId(0),
                activity_id: activity::ActivityId(0),
                allow_immutable: false,
            }),
        }));
        let context = ui.key_context();
        assert_eq!(context, Context::Confirm);
        for chord in ["cmd+k", "cmd+w", "j", "alt+z"] {
            let chord = Chord::parse(chord).expect("a parsable chord");
            assert_eq!(
                ui.resolve_chord(context, &chord, false),
                None,
                "{chord:?} reached past the dialog"
            );
        }
        let esc = Chord::parse("esc").expect("a parsable chord");
        assert_eq!(
            ui.resolve_chord(context, &esc, false).as_deref(),
            Some("confirm.cancel")
        );
    }

    /// Enter accepts a routine confirm (a push); one that destroys or
    /// overrides something stays click-only.
    #[test]
    fn enter_accepts_only_a_routine_confirmation() {
        for routine in [true, false] {
            let mut ui = app();
            ui.push_mode(Mode::Confirm(ConfirmDialog {
                title: "Push?".into(),
                body: Prose::new(),
                confirm_label: "Push".to_owned(),
                look: crate::ConfirmLook {
                    routine,
                    ..Default::default()
                },
                pending: crate::Held::Mutation(PendingMutation {
                    op: mutations::MutationOp::Undo { operation_id: None },
                    tab_id: TabId(0),
                    activity_id: activity::ActivityId(0),
                    allow_immutable: false,
                }),
            }));
            let enter = Chord::parse("enter").expect("a parsable chord");
            let id = ui.resolve_chord(Context::Confirm, &enter, false);
            assert_eq!(id.as_deref(), Some("confirm.accept"));
            let command = ui.registry.get("confirm.accept").expect("a command");
            assert_eq!(
                command.enabled(&ui, &CommandArg::None).is_ok(),
                routine,
                "routine: {routine}"
            );
        }
    }

    /// The base context's plain keys belong to whatever has focus — the revset
    /// box types `j` rather than moving the file selection — but its chords
    /// with a modifier are the window's regardless.
    #[test]
    fn a_focused_input_keeps_the_plain_keys_it_is_typing() {
        let ui = app();
        let plain = Chord::parse("j").expect("a parsable chord");
        assert_eq!(
            ui.resolve_chord(Context::Base, &plain, false).as_deref(),
            Some("file.next")
        );
        assert_eq!(ui.resolve_chord(Context::Base, &plain, true), None);
        let combo = Chord::parse("cmd+k").expect("a parsable chord");
        assert_eq!(
            ui.resolve_chord(Context::Base, &combo, true).as_deref(),
            Some("palette.toggle")
        );
    }

    /// Target mode owns the plain keys and hands the modifier combos back, so
    /// `j` picks a destination while ⌘K still opens the palette.
    #[test]
    fn target_mode_keeps_the_plain_keys_and_passes_the_combos_down() {
        let ui = app();
        let j = Chord::parse("j").expect("a parsable chord");
        assert_eq!(
            ui.resolve_chord(Context::Draft, &j, false).as_deref(),
            Some("draft.candidate.next")
        );
        let combo = Chord::parse("cmd+k").expect("a parsable chord");
        assert_eq!(
            ui.resolve_chord(Context::Draft, &combo, false).as_deref(),
            Some("palette.toggle")
        );
        // Nothing in target mode binds ⌘W, so the base context answers it.
        let close = Chord::parse("cmd+w").expect("a parsable chord");
        assert_eq!(
            ui.resolve_chord(Context::Draft, &close, false).as_deref(),
            Some("tab.close")
        );
    }

    #[test]
    fn the_palette_chord_toggles_the_palette_from_inside_it() {
        crate::tabs::tests::with_cx(|cx| {
            let mut ui = app();
            push_tab(&mut ui, "/tmp/repo");
            press(&mut ui, "cmd+k", cx);
            assert!(ui.palette().is_some());
            assert_eq!(ui.key_context(), Context::Palette);
            press(&mut ui, "cmd+k", cx);
            assert!(ui.palette().is_none());
            assert_eq!(ui.key_context(), Context::Base);
        });
    }

    /// A menu built before a graph reload names rows by commit id. `enabled`
    /// is re-checked when the row is picked, so one the reload dropped can no
    /// longer run its mutation.
    #[test]
    fn a_stale_menu_row_cannot_act_on_a_commit_the_graph_no_longer_has() {
        crate::tabs::tests::with_cx(|cx| {
            let mut ui = app();
            ui.push_mode(Mode::ActivityPopover);
            let gone = RevisionSelection::Commit("deadbeef".to_owned());
            ui.run_command("revision.abandon", CommandArg::Revision(gone), cx);
            // Nothing was queued and nothing was logged: the command refused
            // before it could mint an activity.
            assert!(ui.active().activities.is_empty());
            assert!(ui.active().queued_mutations.is_empty());
            // The popover is still up — the pick was a no-op, not a dismissal.
            assert!(ui.mode(ModeKind::ActivityPopover).is_some());
        });
    }
}

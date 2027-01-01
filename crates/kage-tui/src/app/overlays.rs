//! Theme, clipboard/paste, and overlay (picker/settings/tree) handling.

use super::*;
use kage_client::wire::{ChangedFiles, RewindWhat};
use kage_core::keymap::{ACTIONS, Entry, find_action};
use kage_core::options::{OptionDef, option_from_json, save_options};
use kage_core::permissions::PermissionMode;

use super::ivy::candidate_value;
use crate::overlay::ivy::{
    Candidate, CandidateKind, CandidatePayload, PreviewSpec, actions_for, from_pick_items,
};
use crate::view::{UnicodeWidthStr as _, pad_to_width};

impl App {
    pub(crate) fn run_theme_command(&mut self, rest: &str) {
        let mut parts = rest.splitn(2, char::is_whitespace);
        let sub = parts.next().unwrap_or("");
        let sub_rest = parts.next().unwrap_or("").trim();
        match sub {
            "" | "list" => self.open_theme_picker(),
            "current" => {
                let cur = crate::theme::current().name.clone();
                self.push_info(format!("The theme is {cur}. `/theme` shows the others."));
            }
            "set" => {
                if sub_rest.is_empty() {
                    self.push_error("Use `/theme set <name>`.");
                    return;
                }
                self.set_option("theme", OptionValue::Str(sub_rest.to_owned()));
            }
            other => {
                self.push_error(format!(
                    "`/theme` takes `list`, `set` or `current`, not `{other}`."
                ));
            }
        }
    }

    /// Set option `name` with source `runtime`, through the plugin
    /// runtime when one is wired so `option_set` fires. The change
    /// applies once it reaches the store. A rejected value surfaces
    /// inline.
    pub(crate) fn set_option(&mut self, name: &str, value: OptionValue) {
        let result = match &self.option_setter {
            Some(set) => set(name, value),
            None => lock(&self.options)
                .set(name, value, OptionSource::Runtime)
                .map(drop)
                .map_err(|e| e.to_string()),
        };
        if let Err(err) = result {
            self.push_error(err);
        }
    }

    /// Apply the option changes queued in the store since the last
    /// call. Returns whether anything was applied.
    pub(crate) fn apply_option_changes(&mut self) -> bool {
        let changes = lock(&self.options).take_changes();
        let mut applied = false;
        for change in changes.into_iter().filter(|c| c.old != c.new) {
            let announce = change.source == OptionSource::Runtime;
            applied |= self.apply_option(change.name, &change.new, announce);
        }
        applied
    }

    /// Apply one live option value. Options without a live effect
    /// return `false`. `announce` reports a theme switch, which the
    /// palette picks up from the highlight table.
    pub(crate) fn apply_option(&mut self, name: &str, value: &OptionValue, announce: bool) -> bool {
        match (name, value) {
            ("theme", OptionValue::Str(theme)) => {
                if announce {
                    self.notify(format!("Theme: {theme}"));
                }
            }
            ("mouse", OptionValue::Bool(on)) => {
                self.pending_mouse_capture = Some(*on);
            }
            ("motion", OptionValue::Bool(on)) => {
                crate::view::set_motion(*on);
                if !on {
                    self.greeting = None;
                }
            }
            ("editor", OptionValue::Str(editor)) => self.input.set_modeless(editor == "modeless"),
            ("timeoutlen", OptionValue::Int(ms)) => {
                let ms = u64::try_from(*ms).unwrap_or_default();
                self.sequencer.set_timeout(Duration::from_millis(ms));
            }
            ("input_min_lines" | "input_max_lines", _) => {
                let (min, max) = {
                    let store = lock(&self.options);
                    let rows = |name| {
                        store
                            .get(name)
                            .and_then(OptionValue::as_int)
                            .and_then(|n| u16::try_from(n).ok())
                            .unwrap_or(1)
                    };
                    (rows("input_min_lines"), rows("input_max_lines"))
                };
                crate::layout::set_input_bounds(min, max);
            }
            _ => return false,
        }
        true
    }

    /// Queue an async OS-clipboard image read (Ctrl+V, or `:attach`
    /// with no path). The arboard read can block for hundreds of ms
    /// on some compositors or a stalled clipboard owner, so it runs
    /// on a background thread; the result surfaces through
    /// [`Self::drain_clipboard_attach`] on a later loop pass.
    pub(crate) fn request_clipboard_attach(&mut self) {
        let target = self.clipboard_target();
        let tx = self.attach_tx.clone();
        std::thread::spawn(move || {
            let result = crate::image::clipboard_image()
                .and_then(|bytes| crate::image::from_bytes(&bytes, "clipboard"));
            let _ = tx.send(ClipboardAttach { target, result });
        });
    }

    /// The draft a clipboard read would land in now: the focused view
    /// and the current main-draft generation.
    pub(crate) fn clipboard_target(&self) -> ClipboardTarget {
        ClipboardTarget {
            focus: self.focus,
            generation: self.draft_generation,
        }
    }

    /// Drain completed async clipboard attaches. A completion for a
    /// draft that is no longer live is dropped, so a delayed read never
    /// fills another view or a replaced session. Success attaches the
    /// image and says so; failure pushes the real reason inline so a
    /// setup that does not work is diagnosable, never a silent no-op.
    /// A read that lands after its agent finished is dropped: the
    /// draft is hidden and the agent takes no image.
    pub(crate) fn drain_clipboard_attach(&mut self) {
        while let Ok(ClipboardAttach { target, result }) = self.attach_rx.try_recv() {
            if target != self.clipboard_target() {
                continue;
            }
            if self.focused_read_only() {
                self.notify_read_only_image();
                continue;
            }
            match result {
                Ok(att) => self.attach(att),
                Err(e) => self.push_error(format!("Could not paste the image: {e}")),
            }
        }
    }

    /// Handle a bracketed paste. Route the text to the active surface
    /// first: the approval panel, the inline band, a plugin overlay's
    /// `handle_paste`, the `:` cmdline, or the `/` search line. A
    /// modal that does not accept text swallows the paste so it cannot
    /// land in the hidden main input and silently vanish. Only the
    /// main composer treats a pasted path to an existing image (a
    /// drag-drop, or a copied file) as an attachment, and only a
    /// truly empty paste as a
    /// clipboard image attempt; whitespace is ordinary prompt text.
    /// With no overlay open the main input receives the text verbatim,
    /// except on a read-only view, which has no input to receive it.
    /// A path that looks like an image but fails to load surfaces the
    /// error rather than silently pasting the path.
    pub(crate) fn handle_paste(&mut self, text: &str) {
        if let Some(panel) = self.approval_panel.as_mut() {
            panel.paste(text);
            return;
        }
        if self.paste_into_ivy(text) {
            return;
        }
        if let Some(overlay) = self.plugin_overlay.as_mut() {
            overlay.handle_paste(text);
            return;
        }
        if self.notifications_overlay.is_some()
            || self.help_overlay.is_some()
            || self.todo_list_overlay.is_some()
            || self.context_menu.is_some()
            || self.settings_overlay.is_some()
            || self.keys_overlay.is_some()
            || self.session_tree.is_some()
        {
            return;
        }
        let registry = self.command_registry();
        let permission_modes = self.agent_mode_values();
        if let Some(cl) = self.cmdline.as_mut() {
            let resolver = AppResolver {
                models: &self.model_choices,
                plugin_commands: &self.plugin_commands,
                sessions: self.session_lister.as_ref(),
                theme_dirs: &self.theme_dirs,
                permission_modes,
            };
            cl.paste_str(text, &registry, &resolver);
            return;
        }
        if let Some(line) = self.search_line.as_mut() {
            let empty: [&CommandSpec; 0] = [];
            line.paste_str(text, &empty, &EmptyResolver);
            self.preview_search();
            return;
        }
        if self.focused_read_only() {
            return;
        }
        lock(&self.buffer).set_focus(None);
        if let Some(path) = crate::image::path_if_image(text) {
            match crate::image::load_path(&path) {
                Ok(att) => self.attach(att),
                Err(e) => self.push_error(format!("Could not attach the file: {e}")),
            }
            return;
        }
        if text.is_empty() {
            self.request_clipboard_attach();
            return;
        }
        if let Some(size) = self.input.paste(text) {
            self.notify(format!(
                "This paste is {size}, so it goes as a file the agent reads. Press ctrl+o to put it in the prompt instead."
            ));
        }
    }

    /// `:attach [path]` - queue an image for the next prompt. With a
    /// parsed `path`, load that file; with no argument, pull the image
    /// off the OS clipboard (off-thread, like Ctrl+V). Every failure
    /// path is explained inline (no path + nothing on the clipboard,
    /// no clipboard helper, bad file, unsupported format, too large)
    /// so a non-working setup is diagnosable rather than silent.
    pub(crate) fn attach_image_path(&mut self, path: Option<&str>) {
        let Some(path) = path.filter(|path| !path.is_empty()) else {
            self.request_clipboard_attach();
            return;
        };
        match crate::image::load_path(&kage_core::fsutil::expand_tilde(std::path::Path::new(path)))
        {
            Ok(att) => self.attach(att),
            Err(e) => self.push_error(format!("Could not attach the file: {e}")),
        }
    }

    /// Queue `att` for the next prompt and say so, warning when the
    /// active model is known not to accept images: the engine drops
    /// them from the prompt rather than let the provider fail. An image
    /// that makes the prompt too large to send is refused.
    fn attach(&mut self, att: crate::image::AttachedImage) {
        if !self.input.has_room_for(&att) {
            self.push_error(format!(
                "The image was not attached, because the message would be too large. {}",
                crate::image::room()
            ));
            return;
        }
        let note = att.placeholder();
        self.input.attach_image(att);
        let text_only = self.session_usage.as_ref().and_then(|usage| {
            let usage = lock(usage);
            usage
                .input
                .lacks(kage_core::Modality::Image)
                .then(|| usage.model.clone())
        });
        let (text, level) = match text_only {
            Some(model) => (
                format!("{model} does not accept images, so the image will not be sent."),
                NoticeLevel::Warning,
            ),
            None => (format!("Attached {note}"), NoticeLevel::Info),
        };
        lock(&self.notifications).flash(level, "kage", text);
    }

    /// Show the answer to a command the user ran, such as the current
    /// theme or an empty list, as a notice in the conversation. A flash
    /// confirms a change instead.
    pub(crate) fn push_info(&mut self, msg: impl Into<String>) {
        lock(&self.buffer).push_custom("kage:help", msg, false);
    }

    /// Confirm what the user just did in the prompt's rule.
    pub(crate) fn notify(&mut self, msg: impl Into<String>) {
        lock(&self.notifications).flash(NoticeLevel::Info, "kage", msg);
    }

    /// Say why an image attach was dropped: the focused agent has
    /// finished and cannot take one. `:attach`, Ctrl+V and a late
    /// clipboard read all use this.
    pub(crate) fn notify_read_only_image(&mut self) {
        let agent = self.focused_agent().unwrap_or("the agent");
        self.notify(format!("{agent} has finished, so it cannot take an image."));
    }

    pub(crate) fn run_mouse_command(&mut self, rest: &str) {
        match rest {
            "off" | "disable" => {
                self.set_option("mouse", OptionValue::Bool(false));
                self.notify("Mouse off. Your terminal selects and copies text.");
            }
            "on" | "enable" => {
                self.set_option("mouse", OptionValue::Bool(true));
                self.notify("Mouse on. Drag to select text.");
            }
            "toggle" | "" => {
                let now_enabled =
                    lock(&self.options).get("mouse") != Some(&OptionValue::Bool(true));
                self.set_option("mouse", OptionValue::Bool(now_enabled));
                let state = if now_enabled { "on" } else { "off" };
                self.notify(format!("Mouse {state}"));
            }
            other => {
                self.push_error(format!(
                    "`/mouse` takes `on`, `off` or `toggle`, not `{other}`."
                ));
            }
        }
    }

    /// Open the model picker on the current session's model, marked `*`.
    pub(crate) fn open_model_picker(&mut self) {
        if self.model_choices.is_empty() {
            self.notify("No models are available. Run /login to connect a provider.");
            return;
        }
        let candidates = from_pick_items(CandidateKind::Model, self.model_picker_items());
        self.open_ivy_surface(
            IvySurface::Model,
            "Switch Model \u{b7} /login to add a provider",
            candidates,
        );
        let active = self.canonical_session_model();
        if let (Some(active), Some(panel)) = (active, self.ivy.as_mut()) {
            panel.select_matching(|candidate| {
                kage_core::canonical_model(&candidate_value(candidate)) == active
            });
        }
    }

    /// Apply a refreshed model list to the open model picker. The
    /// selection follows the same model id; one that left the list
    /// falls back to the session's current model.
    pub(crate) fn refresh_model_picker(&mut self) {
        if self.ivy_surface != Some(IvySurface::Model) || !self.ivy_open() {
            return;
        }
        let items = self.model_picker_items();
        let candidates = from_pick_items(CandidateKind::Model, items);
        let active = self.canonical_session_model();
        let previous = self
            .ivy
            .as_ref()
            .and_then(|panel| panel.selected_candidate())
            .map(candidate_value);
        let (previous, fallback) = {
            let Some(panel) = self.ivy.as_mut() else {
                return;
            };
            panel.set_candidates(candidates);
            let kept = previous.as_deref().is_some_and(|value| {
                let value = kage_core::canonical_model(value);
                panel.select_matching(|candidate| {
                    kage_core::canonical_model(&candidate_value(candidate)) == value
                })
            });
            if kept {
                return;
            }
            let fallback = active.as_deref().is_some_and(|value| {
                panel.select_matching(|candidate| {
                    kage_core::canonical_model(&candidate_value(candidate)) == value
                })
            });
            if !fallback {
                panel.select_index(0);
            }
            (previous, fallback)
        };
        let Some(previous) = previous else {
            return;
        };
        let text = if fallback {
            format!("{previous} is no longer listed, so the current model is selected.")
        } else {
            format!("{previous} is no longer listed, so the first model is selected.")
        };
        self.notify(text);
    }

    /// The picker rows for the current model list, marking the
    /// session's model with `*`.
    fn model_picker_items(&self) -> Vec<PickItem> {
        let active = self.canonical_session_model();
        let mut items = self.model_choices.clone();
        if let Some(active) = active {
            for item in &mut items {
                item.badge = Some(if kage_core::canonical_model(&item.value) == active {
                    '*'
                } else {
                    ' '
                });
            }
        }
        items
    }

    /// The session's current model in canonical form, when known.
    fn canonical_session_model(&self) -> Option<String> {
        self.model_id(self.main_usage().as_ref())
            .map(|model| kage_core::canonical_model(&model))
    }

    /// Open the permission picker: the agent's own modes on an
    /// external session, kage's otherwise, with
    /// the session's current pick marked `*`.
    pub(crate) fn open_permission_picker(&mut self) {
        let Some(usage) = &self.session_usage else {
            return;
        };
        let (modes, active, permission) = {
            let usage = lock(usage);
            (
                usage.modes.clone(),
                usage.mode_value.clone(),
                usage.permission_mode,
            )
        };
        if !modes.is_empty() {
            let mut items: Vec<PickItem> = modes
                .into_iter()
                .map(|mode| crate::picker::PickItem {
                    badge: Some(if Some(&mode.value) == active.as_ref() {
                        '*'
                    } else {
                        ' '
                    }),
                    value: mode.value,
                    label: mode.name,
                    group: None,
                    right: mode.description,
                })
                .collect();
            if items.iter().all(|item| item.group.is_none()) {
                items.sort_by(|left, right| left.label.cmp(&right.label));
            }
            self.open_ivy_surface(
                IvySurface::Mode,
                "Switch Mode",
                from_pick_items(CandidateKind::Mode, items),
            );
            return;
        }
        let items: Vec<PickItem> = PermissionMode::ALL
            .map(|mode| PickItem {
                badge: Some(if Some(mode) == permission { '*' } else { ' ' }),
                value: mode.id().to_owned(),
                label: mode.label().to_owned(),
                group: None,
                right: Some(mode.description().to_owned()),
            })
            .into();
        self.open_ivy_surface(
            IvySurface::Permission,
            "Permission Mode",
            from_pick_items(CandidateKind::Permission, items),
        );
        if let (Some(panel), Some(mode)) = (self.ivy.as_mut(), permission) {
            panel.select_matching(|candidate| candidate_value(candidate) == mode.id());
        }
    }

    /// Open the theme list on the theme in use. The selected theme is
    /// shown at once, see [`App::preview_selected_theme`].
    pub(crate) fn open_theme_picker(&mut self) {
        let active = match lock(&self.options).get("theme") {
            Some(OptionValue::Str(name)) => name.clone(),
            _ => "default".to_owned(),
        };
        let items: Vec<PickItem> = crate::theme::Theme::available_names(&self.theme_dirs)
            .into_iter()
            .map(|name| {
                let (label, about) = match name.as_str() {
                    "default" => ("Default", "Follows the background of the terminal"),
                    "kage-shadow" => ("Kage Shadow", "Dark with a violet undertone"),
                    "kage-dawn" => ("Kage Dawn", "Light, on violet-tinted paper"),
                    "kimi-dark" => ("Kimi Dark", "Dark grey with a blue accent"),
                    "kimi-light" => ("Kimi Light", "White with a blue accent"),
                    "terminal" => ("Terminal", "The colors your terminal is set to"),
                    own => (own, "Your theme"),
                };
                PickItem {
                    badge: Some(if name == active { '*' } else { ' ' }),
                    label: label.to_owned(),
                    group: None,
                    right: Some(about.to_owned()),
                    value: name,
                }
            })
            .collect();
        self.open_ivy_surface(
            IvySurface::Theme,
            "Theme",
            from_pick_items(CandidateKind::Theme, items),
        );
        if let Some(panel) = self.ivy.as_mut() {
            panel.select_matching(|candidate| candidate_value(candidate) == active);
        }
    }

    /// Title for the session picker, encoding the active scope and
    /// the `ctrl+a` toggle so the binding is discoverable in-place.
    pub(crate) fn session_picker_title(all: bool) -> &'static str {
        if all {
            "Resume Session \u{b7} all dirs \u{b7} ctrl+a for this dir"
        } else {
            "Resume Session \u{b7} this dir \u{b7} ctrl+a for all dirs"
        }
    }

    /// (Re)build the session picker for the current
    /// [`Self::session_scope_all`] scope, with the session on screen
    /// marked `*`. `allow_empty` keeps the picker open with no rows
    /// (used by the toggle so the user can flip back); the initial
    /// open passes `false` so `Ctrl+S` with nothing to resume is a
    /// no-op rather than an empty dialog.
    pub(crate) fn open_session_picker(&mut self, allow_empty: bool) {
        let Some(lister) = self.session_lister.as_ref() else {
            return;
        };
        let items = lister(self.session_scope_all);
        self.show_session_picker(items, allow_empty);
    }

    /// Paint the session picker on `items`, with the session on screen
    /// marked `*`. `allow_empty` keeps the picker open with no rows
    /// (used by the toggle so the user can flip back); the initial
    /// open passes `false` so `Ctrl+S` with nothing to resume is a
    /// no-op rather than an empty dialog.
    pub(crate) fn show_session_picker(&mut self, items: Vec<PickItem>, allow_empty: bool) {
        let current = self.active_session.map(|id| id.to_string());
        let mut items: Vec<_> = items
            .into_iter()
            .map(|item| {
                let stem = std::path::Path::new(&item.value)
                    .file_stem()
                    .and_then(|s| s.to_str());
                if stem.is_some() && stem == current.as_deref() {
                    item.with_badge('*')
                } else {
                    item
                }
            })
            .collect();
        if items.iter().all(|item| item.group.is_none()) {
            items.sort_by(|left, right| left.label.cmp(&right.label));
        }
        if items.is_empty() && !allow_empty {
            return;
        }
        let mut candidates = from_pick_items(CandidateKind::Session, items);
        for candidate in &mut candidates {
            if let CandidatePayload::Text(value) = &candidate.payload {
                candidate.preview = Some(PreviewSpec::Session(std::path::PathBuf::from(value)));
            }
        }
        let title = Self::session_picker_title(self.session_scope_all);
        self.open_ivy_surface(IvySurface::Session, title, candidates);
    }

    /// Open the F3 history-jump picker: one row per user prompt,
    /// assistant reply, tool call, and notice, newest first.
    /// Resolving scrolls the focused block into view.
    pub(crate) fn open_jump_picker(&mut self) {
        let items: Vec<crate::picker::PickItem> = lock(&self.buffer)
            .jump_targets(72)
            .into_iter()
            .rev()
            .map(|(idx, label)| crate::picker::PickItem {
                value: idx.to_string(),
                label,
                badge: None,
                group: None,
                right: None,
            })
            .collect();
        if items.is_empty() {
            return;
        }
        self.open_ivy_surface(
            IvySurface::Jump,
            "Jump to Message",
            from_pick_items(CandidateKind::Jump, items),
        );
    }

    /// Open the list of earlier prompts, newest first.
    /// Resolving puts the picked one in the editor.
    pub(crate) fn open_prompt_history(&mut self) {
        const SEARCHED_CHARS: usize = 2_000;
        if self.focused_read_only() {
            self.notify_read_only_prompt();
            return;
        }
        let items: Vec<PickItem> = self
            .input
            .history()
            .iter()
            .rev()
            .map(|entry| {
                let words = entry.split_whitespace().collect::<Vec<_>>().join(" ");
                PickItem::simple(entry.as_str())
                    .with_label(words.chars().take(SEARCHED_CHARS).collect::<String>())
            })
            .collect();
        if items.is_empty() {
            self.notify("No earlier prompts yet");
            return;
        }
        let rows = from_pick_items(CandidateKind::History, items);
        self.ivy_surface = None;
        self.open_ivy_surface(IvySurface::History, "Earlier Prompts", rows);
    }

    /// Open the command palette: every command with the key that runs
    /// it, then the actions a key can run in the current editor mode.
    pub(crate) fn open_command_palette(&mut self) {
        let rows = self.palette_rows();
        self.open_ivy_surface(IvySurface::Command, "Commands", rows);
    }

    /// Rebuild the rows of an open command palette, after a package or
    /// an MCP server changed the commands.
    pub(crate) fn refresh_command_palette(&mut self) {
        if self.ivy_surface != Some(IvySurface::Command) || !self.ivy_open() {
            return;
        }
        let rows = self.palette_rows();
        if let Some(panel) = self.ivy.as_mut() {
            panel.set_candidates(rows);
        }
    }

    fn palette_rows(&mut self) -> Vec<Candidate> {
        let mut specs: Vec<&CommandSpec> = Vec::new();
        for spec in self.command_registry() {
            if !specs.iter().any(|known| known.name == spec.name) {
                specs.push(spec);
            }
        }
        let modes = self.edit_state().modes();
        let mut items = Vec::new();
        let mut hidden = Vec::new();
        {
            let keymap = lock(&self.keymap);
            let entries = keymap.entries();
            let key = |spec: &CommandSpec| {
                let bound = entries.iter().find(|entry| {
                    modes.contains(&entry.mode)
                        && matches!(&entry.mapping.rhs, Rhs::Command(line)
                            if spec.names().any(|name| name == line))
                })?;
                Some(crate::keymap::key_labels(bound.lhs))
            };
            for spec in specs {
                items.push(PickItem {
                    value: spec.name.to_owned(),
                    label: format!("/{}  {}", spec.name, spec.description),
                    badge: None,
                    group: Some("Commands".to_owned()),
                    right: key(spec),
                });
            }
            for action in ACTIONS {
                let bound = |entry: &Entry<'_>| matches!(entry.mapping.rhs, Rhs::Action { name, .. } if name == action.name);
                let mapped = entries.iter().any(bound);
                let usable = entries
                    .iter()
                    .any(|entry| modes.contains(&entry.mode) && bound(entry));
                if mapped && !usable {
                    hidden.push(action.name);
                }
            }
        }
        let commands = items.len();
        for action in ACTIONS {
            if action.arg || action.name == "OpenCommandPalette" || hidden.contains(&action.name) {
                continue;
            }
            items.push(PickItem {
                value: action.name.to_owned(),
                label: action.doc.trim_end_matches('.').to_owned(),
                badge: None,
                group: Some("Actions".to_owned()),
                right: self.key_label(action.name),
            });
        }
        let mut rows = from_pick_items(CandidateKind::Command, items);
        for row in &mut rows[commands..] {
            row.payload = CandidatePayload::Action(candidate_value(row));
            row.actions = actions_for(CandidateKind::Command);
            row.actions.truncate(1);
        }
        rows
    }

    /// Run the picked palette row. A command that needs an argument
    /// goes to the prompt for the user to complete.
    pub(crate) fn run_palette_row(&mut self, row: &Candidate) -> Option<AppExit> {
        self.close_ivy();
        let value = candidate_value(row);
        if matches!(row.payload, CandidatePayload::Action(_)) {
            let action = find_action(&value)?.name;
            return crate::keymap::action(action, None).and_then(|action| self.apply(action));
        }
        let registry = self.command_registry();
        let needs_input = registry
            .iter()
            .find(|spec| spec.name == value)
            .is_some_and(|spec| spec.args.iter().any(|arg| !arg.optional()));
        if needs_input && !self.focused_read_only() && self.input.text().is_empty() {
            self.input.splice(0, 0, &format!("/{value} "));
            self.refresh_input_completion();
            return None;
        }
        match self.run_command_line(&value, &registry, '/') {
            CommandResult::Done(exit) => exit,
            CommandResult::ValidationError(message) => {
                self.push_error(message);
                None
            }
        }
    }

    /// Open the `/mcp` picker: one row per configured server of the
    /// main session with its status, and what it offers, why it failed
    /// or that it needs a login.
    pub(crate) fn open_mcp_picker(&mut self) {
        use kage_core::protocol::McpServerStatus;
        if self.mcp_servers.is_empty() {
            self.push_info(
                "No MCP servers are set up. Add one under mcp.servers.<name> in \
                 kage.config.stav, and it starts when you save the file.",
            );
            return;
        }
        let width = self
            .mcp_servers
            .iter()
            .map(|s| s.name.width())
            .max()
            .unwrap_or(0);
        let items: Vec<PickItem> = self
            .mcp_servers
            .iter()
            .map(|server| {
                let (status, detail) = match &server.status {
                    McpServerStatus::Connected => ("connected", mcp_offer(server)),
                    McpServerStatus::Starting => ("starting", "waiting for the server".to_owned()),
                    McpServerStatus::NeedsAuth => ("needs login", "enter to log in".to_owned()),
                    McpServerStatus::Failed { error } => {
                        ("failed", error.lines().next().unwrap_or("").to_owned())
                    }
                };
                let name = pad_to_width(&server.name, width);
                crate::picker::PickItem::simple(server.name.clone())
                    .with_label(format!("{name}  {status:<11}  {detail}"))
            })
            .collect();
        self.open_ivy_surface(
            IvySurface::Mcp,
            "MCP Servers \u{b7} enter restarts, or logs in when needed",
            from_pick_items(CandidateKind::Mcp, items),
        );
    }

    /// Ask the engine for the prompts a rewind can target; the picker
    /// opens when [`kage_core::protocol::HostEvent::PromptList`]
    /// arrives.
    pub(crate) fn begin_rewind(&mut self) {
        let _ = self.send_request(RunRequest::ListPrompts);
    }

    /// Paint the rewind picker on the engine's prompt list: the
    /// conversation's prompts oldest first, each with the files its turn
    /// changed, opened on the newest. Reopening on the same conversation
    /// restores the row the user left. Picking one asks what goes back.
    pub(crate) fn show_rewind_picker(&mut self, prompts: Vec<kage_core::protocol::PastPrompt>) {
        if prompts.is_empty() {
            self.notify("There is nothing to rewind.");
            return;
        }
        let newest = prompts.last().map(|prompt| prompt.at.clone());
        let items: Vec<PickItem> = prompts
            .iter()
            .map(|prompt| {
                let mut item = PickItem::simple(prompt.at.clone())
                    .with_label(rewind_label(&prompt.prompt, REWIND_LABEL_WIDTH));
                if !prompt.files.is_empty() {
                    item = item.with_right(file_names(&prompt.files));
                }
                item
            })
            .collect();
        self.rewind_prompts = prompts;
        let previous = self
            .ivy
            .as_ref()
            .filter(|_| self.ivy_surface == Some(IvySurface::Rewind))
            .and_then(|panel| panel.selected_candidate())
            .map(candidate_value);
        if self.rewind_head != newest {
            self.ivy_surface = None;
        }
        self.rewind_head.clone_from(&newest);
        let reused = self.open_ivy_surface(
            IvySurface::Rewind,
            "Rewind to Before a Prompt",
            from_pick_items(CandidateKind::Rewind, items),
        );
        let target = if reused { previous } else { newest };
        if let (Some(target), Some(panel)) = (target, self.ivy.as_mut()) {
            panel.select_matching(|candidate| candidate_value(candidate) == target);
        }
    }

    /// Ask what goes back to before the prompt with entry id `at`: the
    /// conversation, the files its turns changed, or both.
    pub(crate) fn choose_rewind(&mut self, at: &str) {
        let Some(first) = self.rewind_prompts.iter().position(|p| p.at == at) else {
            return;
        };
        let dropped = &self.rewind_prompts[first..];
        let files: std::collections::BTreeSet<&String> =
            dropped.iter().flat_map(|prompt| &prompt.files).collect();
        let plural = |n: usize, noun: &str| format!("{n} {noun}{}", if n == 1 { "" } else { "s" });
        let prompts = format!("drops {}", plural(dropped.len(), "prompt"));
        let restored = format!("puts back {}", plural(files.len(), "file"));
        let mut rows = vec![(
            "Conversation Only",
            format!("{prompts}, leaves the files"),
            RewindWhat::Conversation,
        )];
        if !files.is_empty() {
            let both = format!("{prompts}, {restored}");
            rows.insert(0, ("Conversation and Files", both, RewindWhat::Both));
            let only = format!("{restored}, keeps the prompts");
            rows.push(("Files Only", only, RewindWhat::Files));
        }
        let title = format!(
            "Rewind to Before \u{201c}{}\u{201d}",
            rewind_label(&dropped[0].prompt, 40)
        );
        let rows = rows
            .into_iter()
            .map(|(label, what_it_does, what)| {
                let request = RunRequest::Rewind {
                    at: at.to_owned(),
                    what,
                    changed: ChangedFiles::Ask,
                };
                (label, what_it_does, request)
            })
            .collect();
        self.show_rewind_choice(&title, rows);
    }

    /// Ask what a rewind does with the files that `changed` since.
    pub(crate) fn ask_about_changed_files(
        &mut self,
        at: &str,
        conversation: bool,
        changed: &[String],
    ) {
        let what = if conversation {
            RewindWhat::Both
        } else {
            RewindWhat::Files
        };
        let request = |changed| RunRequest::Rewind {
            at: at.to_owned(),
            what,
            changed,
        };
        let title = format!("Changed Since That Prompt: {}", file_names(changed));
        self.show_rewind_choice(
            &title,
            vec![
                (
                    "Keep These Changes",
                    "puts back the other files".to_owned(),
                    request(ChangedFiles::Keep),
                ),
                (
                    "Overwrite These Changes",
                    "/redo brings them back".to_owned(),
                    request(ChangedFiles::Overwrite),
                ),
            ],
        );
    }

    fn show_rewind_choice(&mut self, title: &str, rows: Vec<(&str, String, RunRequest)>) {
        let mut items = Vec::new();
        self.rewind_choices.clear();
        for (label, what_it_does, request) in rows {
            items.push(
                PickItem::simple(self.rewind_choices.len().to_string())
                    .with_label(label.to_owned())
                    .with_right(what_it_does),
            );
            self.rewind_choices.push(request);
        }
        self.open_ivy_surface(
            IvySurface::RewindChoice,
            title,
            from_pick_items(CandidateKind::RewindChoice, items),
        );
    }

    /// Drive the settings dialog. Each edit applies live, `Esc`
    /// restores the values it opened with, and a resolve persists.
    pub(crate) fn dispatch_settings_key(
        &mut self,
        key: ratatui::crossterm::event::KeyEvent,
    ) -> Option<AppExit> {
        let overlay = self.settings_overlay.as_mut()?;
        match crate::overlay::OverlayWidget::handle_key(overlay, key) {
            OverlayAction::Stay | OverlayAction::PropagateKey => {
                if let Some((name, value)) = overlay.take_edit() {
                    self.set_option(name, value);
                }
            }
            OverlayAction::Close => {
                let reverts = overlay.reverts();
                self.settings_overlay = None;
                for (name, value) in reverts {
                    self.update_option(name, value);
                }
            }
            OverlayAction::Resolve(value) => {
                self.settings_overlay = None;
                self.apply_settings(&value);
            }
        }
        None
    }

    /// Open the `/keybindings` editor over the keys that work in the
    /// editor style in use.
    pub(crate) fn open_keybindings(&mut self) {
        let modes = if self.input.is_modeless() {
            EditState::Insert.modes().to_vec()
        } else {
            kage_core::keymap::Mode::ALL.to_vec()
        };
        let mut commands: Vec<String> = Vec::new();
        for spec in self.command_registry() {
            let complete = spec.args.iter().all(crate::command::ArgSpec::optional);
            if complete && !commands.iter().any(|known| known == spec.name) {
                commands.push(spec.name.to_owned());
            }
        }
        let overlay = crate::overlay::KeysOverlay::new(&lock(&self.keymap), modes, commands);
        self.keys_overlay = Some(overlay);
    }

    /// Drive the `/keybindings` editor. A resolve saves its edits, and
    /// the host answers with the new keymap.
    pub(crate) fn dispatch_keys_key(&mut self, key: ratatui::crossterm::event::KeyEvent) {
        let Some(overlay) = self.keys_overlay.as_mut() else {
            return;
        };
        match crate::overlay::OverlayWidget::handle_key(overlay, key) {
            OverlayAction::Stay | OverlayAction::PropagateKey => {}
            OverlayAction::Close => self.keys_overlay = None,
            OverlayAction::Resolve(value) => {
                let edits: Vec<crate::overlay::BindingEdit> =
                    serde_json::from_value(value).unwrap_or_default();
                let Some(path) = kage_core::config::Config::default_path() else {
                    self.push_error(
                        "The keybindings were not saved, because there is no home directory.",
                    );
                    return;
                };
                match kage_core::config::Config::save_bindings(&path, &edits) {
                    Ok(()) => self.notify("Keybindings saved"),
                    Err(error) => {
                        self.push_error(format!("Could not save the keybindings: {error}"));
                    }
                }
            }
        }
    }

    /// Open the `?` keyboard reference, built from the live keymap for
    /// the active editor style. Scroll-only: closing is the only
    /// outcome.
    pub(crate) fn open_help(&mut self) {
        let modeless = self.input.is_modeless();
        let editor = if modeless {
            kage_core::config::EditorMode::Modeless
        } else {
            kage_core::config::EditorMode::Vim
        };
        let groups = help_groups(&lock(&self.keymap), editor);
        self.help_overlay = Some(crate::overlay::HelpOverlay::new(&groups, modeless));
    }

    /// Drive the help reference. `Close` and `Resolve` both dismiss:
    /// there is nothing to resolve.
    pub(crate) fn dispatch_help_key(&mut self, key: ratatui::crossterm::event::KeyEvent) {
        let Some(overlay) = self.help_overlay.as_mut() else {
            return;
        };
        match crate::overlay::OverlayWidget::handle_key(overlay, key) {
            crate::overlay::OverlayAction::Close | crate::overlay::OverlayAction::Resolve(_) => {
                self.help_overlay = None;
            }
            crate::overlay::OverlayAction::Stay | crate::overlay::OverlayAction::PropagateKey => {}
        }
    }

    /// Review retained notifications without changing the prompt or conversation.
    pub(crate) fn open_notifications(&mut self) {
        self.notifications_overlay = Some(crate::overlay::NotificationsOverlay::new(
            self.notifications.clone(),
        ));
    }

    /// Route history navigation and review actions without reaching the editor.
    pub(crate) fn dispatch_notifications_key(&mut self, key: ratatui::crossterm::event::KeyEvent) {
        let Some(overlay) = self.notifications_overlay.as_mut() else {
            return;
        };
        match crate::overlay::OverlayWidget::handle_key(overlay, key) {
            crate::overlay::OverlayAction::Close | crate::overlay::OverlayAction::Resolve(_) => {
                self.notifications_overlay = None;
            }
            crate::overlay::OverlayAction::Stay | crate::overlay::OverlayAction::PropagateKey => {}
        }
    }

    /// Open the `/settings` dialog over the current option values.
    pub(crate) fn open_settings(&mut self) {
        let themes = crate::theme::Theme::available_names(&self.theme_dirs);
        self.settings_overlay = Some(SettingsOverlay::new(&lock(&self.options), themes));
    }

    /// [`Self::set_option`], skipped when `name` already holds `value`.
    fn update_option(&mut self, name: &str, value: OptionValue) {
        if lock(&self.options).get(name) != Some(&value) {
            self.set_option(name, value);
        }
    }

    /// Apply the settings-dialog result `{ name: value }`: validate
    /// every option, persist them to the user config file
    /// (comment-preserving), then set the live values and move the
    /// session to a new thinking level. An empty resolve means nothing
    /// changed, and a failed save leaves the live values untouched.
    pub(crate) fn apply_settings(&mut self, value: &serde_json::Value) {
        self.apply_settings_at(value, kage_core::config::Config::default_path());
    }

    /// [`Self::apply_settings`] against an explicit config path. A
    /// `None` path or a failed save reports the error and applies
    /// nothing. Lets tests pin the file instead of the process
    /// environment.
    pub(crate) fn apply_settings_at(
        &mut self,
        value: &serde_json::Value,
        path: Option<std::path::PathBuf>,
    ) {
        let edits: Vec<(&OptionDef, OptionValue)> = value
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(name, value)| {
                let def = kage_core::options::find(name)?;
                Some((def, def.validate(option_from_json(value)?).ok()?))
            })
            .collect();
        if edits.is_empty() {
            self.notify("No settings changed");
            return;
        }
        let Some(path) = path else {
            self.push_error("The settings were not saved, because there is no home directory.");
            return;
        };
        if let Err(e) = save_options(&path, &edits) {
            self.push_error(format!("Could not save the settings: {e}"));
            return;
        }
        for (def, value) in &edits {
            self.update_option(def.name, value.clone());
        }
        self.notify("Settings saved");
        let level = edits.iter().find_map(|(def, value)| match value {
            OptionValue::Str(level) if def.name == "thinking_level" && !level.is_empty() => {
                Some(level.clone())
            }
            _ => None,
        });
        if let Some(level) = level {
            let _ = self.send_request(RunRequest::SetThinkingLevel(level));
        }
    }

    /// Open the `:tree` session browser, querying the wired source,
    /// with the session on screen marked.
    pub(crate) fn open_session_tree(&mut self) {
        let Some(source) = self.session_tree_source.as_ref() else {
            self.push_error("The session list is not available here.");
            return;
        };
        let current = self.active_session.map(|id| id.to_string());
        let mut nodes = source();
        for node in &mut nodes {
            node.is_current |= current.as_deref() == Some(node.id.as_str());
        }
        if nodes.is_empty() {
            self.push_info("There are no sessions yet.");
            return;
        }
        self.session_tree = Some(SessionTreeOverlay::new(nodes));
    }

    pub(crate) fn dispatch_session_tree_key(
        &mut self,
        key: ratatui::crossterm::event::KeyEvent,
    ) -> Option<AppExit> {
        let overlay = self.session_tree.as_mut()?;
        match crate::overlay::OverlayWidget::handle_key(overlay, key) {
            OverlayAction::Stay | OverlayAction::PropagateKey => {}
            OverlayAction::Close => {
                self.session_tree = None;
            }
            OverlayAction::Resolve(value) => {
                self.session_tree = None;
                let action = value.get("action").and_then(|v| v.as_str()).unwrap_or("");
                let path = value.get("path").and_then(|v| v.as_str()).unwrap_or("");
                if path.is_empty() {
                    return None;
                }
                let path = std::path::PathBuf::from(path);
                match action {
                    "resume" => {
                        self.open_session(RunRequest::ResumeSession(path));
                    }
                    "fork" => {
                        let _ = self.send_request(RunRequest::ForkSessionFile(path));
                    }
                    "delete" => {
                        // Stage the deletion behind a confirmation;
                        // the request is only sent once the confirm
                        // overlay resolves Yes.
                        self.pending_tree_delete = Some(path);
                        self.plugin_overlay = Some(Box::new(crate::overlay::ConfirmOverlay::new(
                            "delete session",
                            "Delete this session? This cannot be undone.",
                        )));
                    }
                    _ => {}
                }
            }
        }
        None
    }

    /// Open the agents list in the band over the main session's
    /// agents, with the session on screen selected. A session without
    /// agents only says so.
    pub(crate) fn open_agents(&mut self) {
        let rows = self.agents_list_rows();
        let Some(main) = self.active_session.filter(|_| rows.len() > 1) else {
            self.push_info("This session has no agents yet.");
            return;
        };
        let summary = crate::overlay::agents::summary(&rows);
        let candidates = crate::overlay::agents::candidates(&rows, main);
        self.open_ivy_surface(IvySurface::Agents, &summary, candidates);
        let shown = CandidatePayload::Text(self.focus.unwrap_or(main).to_string());
        if let Some(panel) = self.ivy.as_mut() {
            panel.set_keyed();
            panel.select_matching(|candidate| candidate.payload == shown);
        }
    }

    /// Rebuild the open agents list from the tree, so states, times and
    /// usage stay live. An open action menu keeps the rows it was
    /// opened on.
    pub(crate) fn refresh_agents_list(&mut self) {
        let Some(main) = self.active_session else {
            return;
        };
        let open = self.ivy_surface == Some(IvySurface::Agents)
            && self
                .ivy
                .as_ref()
                .is_some_and(|panel| panel.is_open() && panel.menu().is_none());
        if !open {
            return;
        }
        let rows = self.agents_list_rows();
        let summary = crate::overlay::agents::summary(&rows);
        let candidates = crate::overlay::agents::candidates(&rows, main);
        if let Some(panel) = self.ivy.as_mut() {
            panel.set_source(summary);
            panel.set_candidates(candidates);
        }
    }

    /// Open the `/usage` band over the main session and its agents, and
    /// ask the host for the session's report, which fills in the time,
    /// tools, edits and per-model rows once it arrives.
    pub(crate) fn open_usage(&mut self) {
        self.usage_report = None;
        let (summary, candidates) = self.usage_rows();
        self.open_ivy_surface(IvySurface::Usage, &summary, candidates);
        if let Some(panel) = self.ivy.as_mut() {
            panel.set_keyed();
        }
        if self.active_session.is_some() {
            let _ = self.send_request(RunRequest::SessionUsage);
        }
    }

    /// Rebuild the open `/usage` band, so the live numbers and a report
    /// that arrived show.
    pub(crate) fn refresh_usage_list(&mut self) {
        let open = self.ivy_surface == Some(IvySurface::Usage)
            && self.ivy.as_ref().is_some_and(IvyPanel::is_open);
        if !open {
            return;
        }
        let (summary, candidates) = self.usage_rows();
        if let Some(panel) = self.ivy.as_mut() {
            panel.set_source(summary);
            panel.set_candidates(candidates);
        }
    }

    /// The `/usage` band's status and rows, from the main session's
    /// live numbers, its agents and the host's report.
    fn usage_rows(&self) -> (String, Vec<crate::overlay::ivy::Candidate>) {
        let session = self.main_usage().unwrap_or_default();
        let agents: Vec<crate::overlay::usage::AgentUsage> = self
            .active_session
            .map(|main| {
                self.agents
                    .under(main)
                    .into_iter()
                    .map(|(_, node)| crate::overlay::usage::AgentUsage {
                        name: node.agent.clone(),
                        model: node.model.clone(),
                        tokens: node.usage.total,
                        cost: node.usage.cost,
                        cost_status: node.usage.cost_status,
                        tool_calls: node.tool_calls,
                        run_ms: node
                            .took
                            .or_else(|| node.started.map(|started| started.elapsed()))
                            .map(|took| u64::try_from(took.as_millis()).unwrap_or(u64::MAX)),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let view = crate::overlay::usage::UsageView {
            session: &session,
            agents: &agents,
            report: self.usage_report.as_deref(),
            now: chrono::Utc::now(),
        };
        (
            crate::overlay::usage::summary(&view),
            crate::overlay::usage::candidates(&view),
        )
    }

    /// Open the todo-list viewer over the transcript's latest
    /// `todo_list` write. A session that never tracked a plan only
    /// says so.
    pub(crate) fn open_todo_list(&mut self) {
        let strip = crate::view::todo::from_blocks(lock(&self.buffer).blocks());
        if !strip.tracked {
            self.push_info("This session has no todo list yet.");
            return;
        }
        self.todo_list_overlay = Some(crate::overlay::TodoListOverlay::new(&strip));
    }

    /// Drive the todo-list viewer. A read-only surface: any key it
    /// does not scroll with closes it.
    pub(crate) fn dispatch_todo_list_key(&mut self, key: ratatui::crossterm::event::KeyEvent) {
        let Some(overlay) = self.todo_list_overlay.as_mut() else {
            return;
        };
        match crate::overlay::OverlayWidget::handle_key(overlay, key) {
            crate::overlay::OverlayAction::Close | crate::overlay::OverlayAction::Resolve(_) => {
                self.todo_list_overlay = None;
            }
            crate::overlay::OverlayAction::Stay | crate::overlay::OverlayAction::PropagateKey => {}
        }
    }

    /// Drive the active plugin dialog overlay, or the
    /// `:tree` delete confirmation hosted in the same slot. The
    /// overlay owns its keys; on resolve/close the chosen value is
    /// sent back to the parked worker through [`Self::active_dialog`]
    /// (plugin dialogs) or completes the staged session deletion,
    /// then the overlay is dismissed.
    pub(crate) fn dispatch_plugin_overlay_key(
        &mut self,
        key: ratatui::crossterm::event::KeyEvent,
    ) -> Option<AppExit> {
        let overlay = self.plugin_overlay.as_mut()?;
        match crate::overlay::OverlayWidget::handle_key(overlay.as_mut(), key) {
            OverlayAction::Stay | OverlayAction::PropagateKey => {}
            OverlayAction::Close => {
                self.plugin_overlay = None;
                self.pending_tree_delete = None;
                self.pending_ivy_action = None;
                if let Some(state) = self.active_dialog.take() {
                    let answer = state.cancelled();
                    let _ = state.reply().send(answer);
                }
            }
            OverlayAction::Resolve(value) => {
                self.plugin_overlay = None;
                if let Some((action, candidate)) = self.pending_ivy_action.take() {
                    if value.as_bool() == Some(true) {
                        self.perform_ivy_action(action, &candidate);
                    }
                    return None;
                }
                if let Some(path) = self.pending_tree_delete.take() {
                    if value.as_bool() == Some(true) {
                        let _ = self.send_request(RunRequest::DeleteSession(path));
                    }
                    return None;
                }
                if let Some(state) = self.active_dialog.take() {
                    let answer = state.resolved(&value);
                    let _ = state.reply().send(answer);
                }
            }
        }
        None
    }

    /// Drive the approval panel. Every answer resolves the waiting
    /// request, so the parked run always resumes.
    pub(crate) fn dispatch_permission_key(
        &mut self,
        key: ratatui::crossterm::event::KeyEvent,
    ) -> Option<AppExit> {
        self.approval_key_at(key, Instant::now());
        None
    }

    /// Feed `key`, pressed at `now`, to the approval panel.
    pub(crate) fn approval_key_at(
        &mut self,
        key: ratatui::crossterm::event::KeyEvent,
        now: Instant,
    ) {
        let Some(panel) = self.approval_panel.as_mut() else {
            return;
        };
        match panel.handle_key_at(key, now) {
            ApprovalOutcome::Stay => {}
            ApprovalOutcome::Decide(decision) => self.answer_permission(decision),
            ApprovalOutcome::Feedback(text) => self.answer_with_feedback(text),
            ApprovalOutcome::RejectPlan => {
                self.answer_permission(PermissionDecision::Deny);
                let _ = self.send_request(RunRequest::PlanMode { on: false });
            }
            ApprovalOutcome::Answer(answers) => self.answer_question(answers),
        }
    }
}

/// What a live MCP server offers, as the `/mcp` picker lists it: its
/// tools, then its prompts and resources when it has any.
fn mcp_offer(server: &kage_core::protocol::McpServerInfo) -> String {
    let count = |n: usize, what: &str| {
        let s = if n == 1 { "" } else { "s" };
        format!("{n} {what}{s}")
    };
    let mut parts = vec![count(
        usize::try_from(server.tools).unwrap_or(usize::MAX),
        "tool",
    )];
    if !server.prompts.is_empty() {
        parts.push(count(server.prompts.len(), "prompt"));
    }
    if !server.resources.is_empty() {
        parts.push(count(server.resources.len(), "resource"));
    }
    if !server.templates.is_empty() {
        parts.push(count(server.templates.len(), "template"));
    }
    parts.join(" \u{b7} ")
}

/// The last parts of `files`, the first two of them and how many more.
fn file_names(files: &[String]) -> String {
    let names: Vec<&str> = files
        .iter()
        .take(2)
        .map(|file| file.rsplit('/').next().unwrap_or(file))
        .collect();
    let names = names.join(", ");
    match files.len().saturating_sub(2) {
        0 => names,
        more => format!("{names} and {more} more"),
    }
}

/// How wide a rewind picker row's label may grow before it is cut.
const REWIND_LABEL_WIDTH: usize = 72;

/// One-line label for a rewound prompt, cut to `max`: the first line
/// of its first text block, else a note for an image-only prompt.
fn rewind_label(prompt: &[kage_core::Content], max: usize) -> String {
    let line = prompt
        .iter()
        .find_map(|block| match block {
            kage_core::Content::Text { text } => {
                Some(text.lines().next().unwrap_or_default().to_owned())
            }
            kage_core::Content::Image { mime, .. } => Some(format!("[image {mime}]")),
            _ => None,
        })
        .unwrap_or_else(|| "(no text)".to_owned());
    if line.chars().count() <= max {
        return line;
    }
    let cut: String = line.chars().take(max).collect();
    format!("{cut}\u{2026}")
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::*;

    fn press(app: &mut App, code: KeyCode) {
        app.dispatch_settings_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn settings_app(name: &str) -> (App, mpsc::Receiver<RunRequest>) {
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(crate::events::shared_buffer(), tx);
        app.open_settings();
        let target = kage_core::options::OPTIONS
            .iter()
            .position(|def| def.name == name)
            .unwrap();
        for _ in 0..target {
            press(&mut app, KeyCode::Down);
        }
        (app, rx)
    }

    #[test]
    fn cycling_editor_applies_live_and_esc_restores_it() {
        let (mut app, _rx) = settings_app("editor");
        app.input.set_modeless(true);
        press(&mut app, KeyCode::Right);
        assert!(app.apply_option_changes());
        assert!(!app.input.is_modeless());
        press(&mut app, KeyCode::Esc);
        assert!(app.settings_overlay.is_none());
        assert!(app.apply_option_changes());
        assert!(app.input.is_modeless());
    }

    #[test]
    fn enter_persists_the_edited_options() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kage.config.stav");
        std::fs::write(&path, "ui.mouse = true\n").unwrap();
        let (mut app, rx) = settings_app("thinking_level");
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Down);
        for c in "0.5".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        let overlay = app.settings_overlay.as_mut().unwrap();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let OverlayAction::Resolve(value) =
            crate::overlay::OverlayWidget::handle_key(overlay, enter)
        else {
            panic!("enter resolves");
        };
        app.apply_settings_at(&value, Some(path.clone()));
        let cfg = kage_core::config::Config::load(&path).unwrap();
        assert_eq!(cfg.ui.thinking_level.as_deref(), Some("ultra"));
        assert!((cfg.loop_settings.compaction_threshold - 0.5).abs() < f32::EPSILON);
        assert_eq!(
            lock(&app.options).get("compaction_threshold"),
            Some(&OptionValue::Float(0.5))
        );
        assert_eq!(
            rx.try_recv(),
            Ok(RunRequest::SetThinkingLevel("ultra".into()))
        );
    }
}

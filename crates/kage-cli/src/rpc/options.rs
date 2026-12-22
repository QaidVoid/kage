//! The model, thinking and mode config options of a client session.

use kage_acp::acp::{
    SessionConfigCategory, SessionConfigKind, SessionConfigOption, SessionConfigSelectOption,
};
use kage_core::ThinkingLevel;
use kage_core::permissions::PermissionAction;
use kage_core::protocol::{CommandKind, SessionState};
use kage_jsonrpc::RpcError;
use kage_provider::ProviderRegistry;

use crate::engine::{AUTO_THINKING, SessionSpec};

/// How many reported states a catch-up may swallow before the filter
/// gives up and forwards, so a change the engine can never reproduce
/// cannot wedge it.
pub(super) const CATCH_UP_CAP: u32 = 8;

/// What a client session's config options last showed.
pub(super) struct Shown {
    pub(super) settings: Settings,
    /// Set while the engine has yet to apply a change the client made, so
    /// the older states it still reports are not sent back to the client.
    pub(super) catching_up: bool,
    /// The fields the pending change touches, so a state differing in an
    /// unchanged field is forwarded while the rest is swallowed.
    pub(super) changed: Changed,
    /// Reported states swallowed while catching up.
    pub(super) swallowed: u32,
}

impl Shown {
    /// A `Shown` that has nothing pending.
    pub(super) fn fresh(settings: Settings) -> Self {
        Self {
            settings,
            catching_up: false,
            changed: Changed::default(),
            swallowed: 0,
        }
    }

    /// Takes in a state the engine reported, and says whether the client
    /// has to hear of it.
    pub(super) fn observe(&mut self, settings: &Settings) -> bool {
        if self.catching_up {
            self.swallowed += 1;
            let unrelated = !self.changed.agree(settings, &self.settings);
            let settled = *settings == self.settings;
            let overdue = self.swallowed > CATCH_UP_CAP;
            if unrelated || settled || overdue {
                self.catching_up = false;
            }
            if !unrelated && !settled && !overdue {
                return false;
            }
        }
        if *settings == self.settings {
            return false;
        }
        self.settings = settings.clone();
        true
    }
}

/// The settings fields a client change touches, so the catch-up filter
/// can tell the requested fields from the rest.
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag per settings field a client command can change"
)]
#[derive(Default)]
pub(super) struct Changed {
    model: bool,
    thinking: bool,
    /// The permission mode and plan mode, which are set together.
    mode: bool,
    swarm: bool,
    goal: bool,
}

impl Changed {
    /// Records the fields `commands` change.
    pub(super) fn absorb(&mut self, commands: &[CommandKind]) {
        for command in commands {
            match command {
                CommandKind::SetModel { .. } => self.model = true,
                CommandKind::SetThinking { .. } => self.thinking = true,
                CommandKind::SetPermissionMode { .. } | CommandKind::PlanMode { .. } => {
                    self.mode = true;
                }
                CommandKind::SwarmMode { .. } => self.swarm = true,
                CommandKind::SetGoal { .. } => self.goal = true,
                _ => {}
            }
        }
    }

    /// Whether `settings` and `requested` agree everywhere the pending
    /// change did not touch, so only the changed fields can still move.
    fn agree(&self, settings: &Settings, requested: &Settings) -> bool {
        (self.model || settings.model == requested.model)
            && (self.thinking || settings.thinking == requested.thinking)
            && (self.mode || (settings.mode == requested.mode && settings.plan == requested.plan))
            && (self.swarm || settings.swarm == requested.swarm)
            && (self.goal || settings.goal == requested.goal)
    }
}

/// The session settings a client sees and changes as config options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Settings {
    pub(super) model: String,
    /// `None` is the automatic level, offered as `default`.
    pub(super) thinking: Option<ThinkingLevel>,
    /// Levels the model accepts, the other `thinking` choices.
    pub(super) levels: Vec<ThinkingLevel>,
    pub(super) mode: Option<PermissionAction>,
    /// Whether the session plans before it changes anything, which
    /// rides above the permission mode.
    pub(super) plan: bool,
    /// Whether the session delegates repeated work through `swarm`.
    pub(super) swarm: bool,
    /// The goal the session works toward, if set.
    pub(super) goal: Option<String>,
}

impl Settings {
    pub(super) fn of(spec: &SessionSpec, registry: &ProviderRegistry) -> Self {
        let mut state = SessionState {
            model: spec.model.clone(),
            thinking: spec.cx.thinking_level,
            permission_mode: spec.gate.mode(),
            ..SessionState::default()
        };
        crate::engine::fit_to_model(&mut state, registry);
        Self::from(&state)
    }

    /// The settings a new session on `model` opens with.
    pub(super) fn fresh(model: &str, registry: &ProviderRegistry) -> Self {
        Self::fitted(
            SessionState {
                model: model.to_owned(),
                ..SessionState::default()
            },
            registry,
        )
    }

    /// The settings the recorded session `replay` ended with: its model,
    /// thinking level, plan mode and swarm. The permission mode and the
    /// goal are not recorded, so they show the defaults.
    pub(super) fn recorded(
        replay: &kage_session::ReplayResult,
        registry: &ProviderRegistry,
    ) -> Self {
        Self::fitted(
            SessionState {
                model: replay.model.clone(),
                thinking: replay
                    .thinking_level
                    .as_deref()
                    .and_then(ThinkingLevel::parse),
                plan: replay.plan_mode.unwrap_or(false),
                swarm: replay.swarm_mode.unwrap_or(false),
                ..SessionState::default()
            },
            registry,
        )
    }

    /// The settings of `state` once fitted to its model's thinking levels.
    fn fitted(mut state: SessionState, registry: &ProviderRegistry) -> Self {
        crate::engine::fit_to_model(&mut state, registry);
        Self::from(&state)
    }

    /// Sets option `id` to `value` and returns the engine commands that
    /// make the same change, in order. A new model brings the thinking
    /// levels it accepts, and a chosen level it refuses goes back to
    /// auto, which sends the nearest one it takes. `models` are the models the
    /// client may pick and `registry` the providers in effect: a model
    /// the list does not name yet is still accepted when `registry`
    /// can run it, so a list that lags the providers never refuses a
    /// working pick. Leaving plan mode for a regular mode needs two
    /// commands, so a change can be more than one.
    pub(super) fn apply(
        &mut self,
        models: &[SessionConfigSelectOption],
        registry: &ProviderRegistry,
        id: &str,
        value: &str,
    ) -> Result<Vec<CommandKind>, RpcError> {
        let invalid = || RpcError::new(-32602, format!("invalid value {value} for option {id}"));
        match id {
            "model" => {
                if value != self.model
                    && !models.iter().any(|m| m.value == value)
                    && registry.resolve(value).is_err()
                {
                    let provider =
                        kage_core::split_model(value).map_or(value, |(prefix, _)| prefix);
                    return Err(RpcError::new(
                        -32602,
                        format!(
                            "invalid value {value} for option model: \
                             no provider {provider} on this host; its key may be \
                             unavailable to the shared host or the provider is not \
                             in the config it loaded"
                        ),
                    ));
                }
                value.clone_into(&mut self.model);
                self.levels = crate::runtime_env::reasoning_for(registry, value).levels();
                let mut commands = vec![CommandKind::SetModel {
                    model: value.to_owned(),
                }];
                let refused =
                    |level: &ThinkingLevel| !self.levels.is_empty() && !self.levels.contains(level);
                if self.thinking.as_ref().is_some_and(refused) {
                    self.thinking = None;
                    commands.push(CommandKind::SetThinking { level: None });
                }
                Ok(commands)
            }
            "thinking" => {
                let level = if value == AUTO_THINKING {
                    None
                } else {
                    let level = ThinkingLevel::parse(value).ok_or_else(invalid)?;
                    if !self.levels.contains(&level) {
                        return Err(invalid());
                    }
                    Some(level)
                };
                self.thinking = level;
                Ok(vec![CommandKind::SetThinking { level }])
            }
            "mode" => {
                let mut commands = Vec::new();
                if value == PLAN_MODE {
                    self.plan = true;
                    commands.push(CommandKind::PlanMode { on: true });
                    return Ok(commands);
                }
                let (_, mode, ..) = MODES.iter().find(|m| m.0 == value).ok_or_else(invalid)?;
                if self.plan {
                    self.plan = false;
                    commands.push(CommandKind::PlanMode { on: false });
                }
                self.mode = *mode;
                commands.push(CommandKind::SetPermissionMode { mode: *mode });
                Ok(commands)
            }
            "swarm" => {
                let on = match value {
                    "on" => true,
                    "off" => false,
                    _ => return Err(invalid()),
                };
                self.swarm = on;
                Ok(vec![CommandKind::SwarmMode { on }])
            }
            "goal" => {
                // The engine filters a whitespace-only goal the same
                // way, so the requested settings stay reachable.
                let goal = if value.trim().is_empty() {
                    None
                } else {
                    Some(value.to_owned())
                };
                self.goal.clone_from(&goal);
                Ok(vec![CommandKind::SetGoal { goal }])
            }
            _ => Err(RpcError::new(-32602, format!("unknown config option {id}"))),
        }
    }

    /// The mode id a `current_mode_update` names: `plan` while the
    /// session plans, else the permission mode's id.
    pub(super) fn mode_id(&self) -> &'static str {
        if self.plan {
            PLAN_MODE
        } else {
            MODES
                .iter()
                .find(|m| m.1 == self.mode)
                .map_or("default", |m| m.0)
        }
    }
}

impl From<&SessionState> for Settings {
    fn from(state: &SessionState) -> Self {
        Self {
            model: state.model.clone(),
            thinking: state.thinking,
            levels: state.thinking_levels.clone(),
            mode: state.permission_mode,
            plan: state.plan,
            swarm: state.swarm,
            goal: state.goal.clone(),
        }
    }
}

/// A permission mode: its value in the `mode` option, the override it
/// applies, a label and a description.
pub(crate) type PermissionMode = (
    &'static str,
    Option<PermissionAction>,
    &'static str,
    &'static str,
);

/// The permission modes of the `mode` option, named as `/permission`
/// names them.
pub(crate) const MODES: [PermissionMode; 4] = [
    (
        "default",
        None,
        "Ask When Needed",
        "Built-in tools run unless a config rule says otherwise; MCP tools ask",
    ),
    (
        "ask",
        Some(PermissionAction::Ask),
        "Always Ask",
        "Every tool call needs your approval first, reads included",
    ),
    (
        "allow",
        Some(PermissionAction::Allow),
        "Never Ask",
        "Everything runs without asking; only configured denies refuse",
    ),
    (
        "deny",
        Some(PermissionAction::Deny),
        "Read Only",
        "Reads, searches and fetches run; edits, commands and agents are refused",
    ),
];

/// The id of plan mode in the `mode` option and on
/// `current_mode_update`.
pub(crate) const PLAN_MODE: &str = "plan";

/// The id of every mode [`config_options`] offers: each value of a list
/// of modes, and the option itself for one that switches on and off.
pub(crate) fn offered_modes() -> Vec<String> {
    let mut ids = Vec::new();
    for option in config_options(&[], &Settings::from(&SessionState::default())) {
        if option.category != Some(SessionConfigCategory::Mode) {
            continue;
        }
        if option.options.iter().any(|choice| choice.value == "on") {
            ids.push(option.id);
        } else {
            ids.extend(option.options.into_iter().map(|choice| choice.value));
        }
    }
    ids
}

/// The model, thinking and mode options showing `settings`. The model
/// option offers `models`, plus the current model when they lack it.
pub(super) fn config_options(
    models: &[SessionConfigSelectOption],
    settings: &Settings,
) -> Vec<SessionConfigOption> {
    let mut model_choices = models.to_vec();
    if !models.iter().any(|m| m.value == settings.model) {
        model_choices.insert(0, choice(&settings.model, &settings.model, None));
    }
    let auto = choice(
        AUTO_THINKING,
        "auto",
        Some("High, or the nearest level the model accepts"),
    );
    let levels = settings
        .levels
        .iter()
        .map(|level| choice(level.as_str(), level.label(), None));
    let mode_values = MODES
        .iter()
        .map(|(value, _, name, description)| choice(value, name, Some(description)))
        .chain(std::iter::once(choice(
            PLAN_MODE,
            "Plan",
            Some("Read-only until the agent presents a plan"),
        )));
    vec![
        select(
            "model",
            "Model",
            SessionConfigCategory::Model,
            &settings.model,
            model_choices,
        ),
        select(
            "thinking",
            "Thinking",
            SessionConfigCategory::ThoughtLevel,
            settings
                .thinking
                .map_or(AUTO_THINKING, ThinkingLevel::as_str),
            std::iter::once(auto).chain(levels).collect(),
        ),
        select(
            "mode",
            "Mode",
            SessionConfigCategory::Mode,
            settings.mode_id(),
            mode_values.collect(),
        ),
        select(
            "swarm",
            "Swarm",
            SessionConfigCategory::Mode,
            if settings.swarm { "on" } else { "off" },
            vec![
                choice("off", "Off", Some("Do the work in this session")),
                choice("on", "On", Some("Delegate repeated work to swarm batches")),
            ],
        ),
        text(
            "goal",
            "Goal",
            Some("What done looks like; the session keeps working until a turn meets it"),
            settings.goal.as_deref().unwrap_or_default(),
        ),
    ]
}

fn select(
    id: &str,
    name: &str,
    category: SessionConfigCategory,
    current: &str,
    options: Vec<SessionConfigSelectOption>,
) -> SessionConfigOption {
    SessionConfigOption {
        id: id.to_owned(),
        name: name.to_owned(),
        description: None,
        category: Some(category),
        kind: SessionConfigKind::Select,
        current_value: current.to_owned(),
        options,
    }
}

fn text(id: &str, name: &str, description: Option<&str>, current: &str) -> SessionConfigOption {
    SessionConfigOption {
        id: id.to_owned(),
        name: name.to_owned(),
        description: description.map(str::to_owned),
        category: None,
        kind: SessionConfigKind::Text,
        current_value: current.to_owned(),
        options: Vec::new(),
    }
}

pub(super) fn choice(
    value: &str,
    name: &str,
    description: Option<&str>,
) -> SessionConfigSelectOption {
    SessionConfigSelectOption {
        value: value.to_owned(),
        name: name.to_owned(),
        description: description.map(str::to_owned),
    }
}

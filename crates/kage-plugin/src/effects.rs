//! What a package handler asks the host to do.
//!
//! A handler is a pure function. It returns a list of effects, and the
//! host performs them after the handler returned. The Stav checker
//! already limits which effects each kind of handler may return, so one
//! decoder reads them all.

use std::time::{Duration, Instant};

use kage_core::highlight::HlSpec;
use stav::Value;

use crate::session_effects::SessionAction;

/// The longest text a handler may return in one field.
pub const TEXT_BYTES: usize = 1024 * 1024;

/// The shortest interval of a repeating timer.
const MIN_INTERVAL: Duration = Duration::from_millis(50);

/// One effect a handler returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Insert text into the prompt draft of the client that ran the
    /// command.
    Insert(String),
    /// Show text to the client that ran the command.
    Show(String),
    /// Show text in the status bar. Empty text removes it.
    Badge(String),
    /// Notify the user.
    Note(String),
    /// Fire an event other handlers may subscribe to.
    Emit(Emit),
    /// Run a timer of the same package. A pending run of that timer is
    /// replaced.
    Arm(Arm),
    /// Drop the pending run of a timer.
    Cancel(String),
    /// Read or change a session.
    Session(SessionAction),
    /// Set an option, with the value as text.
    SetOption {
        /// The option.
        name: String,
        /// Its new value.
        value: String,
    },
    /// Style a highlight group.
    Highlight {
        /// The group.
        group: String,
        /// Its style.
        spec: HlSpec,
    },
    /// Run the timer `key` with something the host knows.
    Read {
        /// The timer that receives the result as JSON text.
        key: String,
        /// What to read.
        what: Read,
    },
    /// Restart an MCP server of the session before its next run.
    RestartMcp(String),
}

/// What a package reads from the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Read {
    /// The option values by name.
    Options,
    /// The names of the themes.
    Themes,
    /// The style of a highlight group, with its links followed.
    Highlight(String),
}

/// An event a package fires.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Emit {
    /// The event name.
    pub event: String,
    /// The value handlers match their pattern against.
    pub matched: String,
    /// The JSON text delivered to each handler.
    pub payload: String,
}

/// A timer run a package asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Arm {
    /// The timer to run.
    pub key: String,
    /// The text its handler receives.
    pub payload: String,
    /// When it first runs.
    pub due: Instant,
    /// How often it runs again, for a repeating timer.
    pub every: Option<Duration>,
}

impl Arm {
    /// Run the timer `key` with `payload` as soon as possible.
    pub(crate) fn now(key: String, payload: String) -> Self {
        Self {
            key,
            payload,
            due: Instant::now(),
            every: None,
        }
    }
}

/// Read the effects a handler returned.
///
/// # Errors
///
/// Returns what is wrong with the value. A checked handler can only
/// cause the size and duration errors.
pub(crate) fn decode(value: &Value) -> Result<Vec<Effect>, String> {
    let Value::List(items) = value else {
        return Err("the handler did not return a list".to_owned());
    };
    items.iter().map(effect).collect()
}

fn effect(value: &Value) -> Result<Effect, String> {
    let Value::Variant { name, fields, .. } = value else {
        return Err("the handler returned a value that is not an effect".to_owned());
    };
    let fields = Fields {
        effect: name,
        fields: fields.as_deref().unwrap_or_default(),
    };
    let now = Instant::now();
    Ok(match name.as_str() {
        "insert" => Effect::Insert(fields.text("text")?),
        "show" => Effect::Show(fields.text("text")?),
        "badge" => Effect::Badge(fields.line("text")?),
        "note" => Effect::Note(fields.text("text")?),
        "emit" => Effect::Emit(Emit {
            event: fields.line("event")?,
            matched: fields.line("pattern")?,
            payload: fields.text("payload")?,
        }),
        "schedule" => fields.arm(now, None)?,
        "defer" => fields.arm(fields.after(now, fields.millis("delay_ms")?)?, None)?,
        "repeat" => {
            let every = fields.millis("every_ms")?.max(MIN_INTERVAL);
            fields.arm(fields.after(now, every)?, Some(every))?
        }
        "cancel" => Effect::Cancel(fields.line("key")?),
        "set_option" => Effect::SetOption {
            name: fields.line("name")?,
            value: fields.line("value")?,
        },
        "highlight" => Effect::Highlight {
            group: fields.line("group")?,
            spec: fields.style()?,
        },
        "read_options" => fields.read(Read::Options)?,
        "read_themes" => fields.read(Read::Themes)?,
        "read_highlight" => fields.read(Read::Highlight(fields.line("group")?))?,
        "restart_mcp" => Effect::RestartMcp(fields.line("server")?),
        _ => Effect::Session(fields.session()?),
    })
}

struct Fields<'a> {
    effect: &'a str,
    fields: &'a [(String, Value)],
}

impl Fields<'_> {
    fn get(&self, name: &str) -> Result<&Value, String> {
        self.fields
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
            .ok_or_else(|| format!("{}: no field `{name}`", self.effect))
    }

    fn text(&self, name: &str) -> Result<String, String> {
        match self.get(name)? {
            Value::Str(text) if text.len() <= TEXT_BYTES => Ok(text.clone()),
            _ => Err(format!("{}: `{name}` is too long", self.effect)),
        }
    }

    /// Text that names something or fills one line.
    fn line(&self, name: &str) -> Result<String, String> {
        let text = self.text(name)?;
        if text.contains(|c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')) {
            return Err(format!("{}: `{name}` must be a single line", self.effect));
        }
        Ok(text)
    }

    fn read(&self, what: Read) -> Result<Effect, String> {
        let key = self.line("key")?;
        Ok(Effect::Read { key, what })
    }

    fn style(&self) -> Result<HlSpec, String> {
        let name = |field| self.line(field).map(|s| (!s.is_empty()).then_some(s));
        let flag = |field| Ok::<_, String>(matches!(self.get(field)?, Value::Bool(true)));
        Ok(HlSpec {
            fg: name("fg")?,
            bg: name("bg")?,
            bold: flag("bold")?,
            italic: flag("italic")?,
            underline: flag("underline")?,
            dim: flag("dim")?,
            reverse: flag("reverse")?,
            link: name("link")?,
        })
    }

    /// A duration, with a negative one read as zero.
    fn millis(&self, name: &str) -> Result<Duration, String> {
        match self.get(name)? {
            Value::Int(ms) => Ok(Duration::from_millis(u64::try_from(*ms).unwrap_or(0))),
            _ => Err(format!("{}: `{name}` is not a number", self.effect)),
        }
    }

    fn after(&self, now: Instant, delay: Duration) -> Result<Instant, String> {
        now.checked_add(delay)
            .ok_or_else(|| format!("{}: the delay is too long", self.effect))
    }

    fn arm(&self, due: Instant, every: Option<Duration>) -> Result<Effect, String> {
        Ok(Effect::Arm(Arm {
            key: self.line("key")?,
            payload: self.text("payload")?,
            due,
            every,
        }))
    }

    fn session(&self) -> Result<SessionAction, String> {
        Ok(match self.effect {
            "fork" => SessionAction::Fork {
                at: self.line("at")?,
            },
            "fork_to" => SessionAction::ForkTo {
                at: self.line("at")?,
            },
            "switch" => SessionAction::Switch {
                target: self.line("target")?,
            },
            "label" => SessionAction::Label {
                anchor: self.line("anchor")?,
                text: self.line("text")?,
            },
            "append" => SessionAction::Append {
                kind: self.line("kind")?,
                data: self.text("data")?,
            },
            "send" => SessionAction::Send {
                text: self.text("text")?,
                trigger_turn: matches!(self.get("trigger_turn")?, Value::Bool(true)),
            },
            "compact" => SessionAction::Compact,
            "read_sessions" => SessionAction::ReadSessions {
                key: self.line("key")?,
            },
            "read_entries" => SessionAction::ReadEntries {
                key: self.line("key")?,
            },
            "read_usage" => SessionAction::ReadUsage {
                key: self.line("key")?,
            },
            other => return Err(format!("unknown effect `{other}`")),
        })
    }
}

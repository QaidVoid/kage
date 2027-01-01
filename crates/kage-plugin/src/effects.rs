//! What a package handler asks the host to do.
//!
//! A handler is a pure function. It returns a list of effects, and the
//! host performs them after the handler returned. The Stav checker
//! already limits which effects each kind of handler may return, so one
//! decoder reads them all.

use std::time::{Duration, Instant};

use kage_core::highlight::HlSpec;
use serde_json::{Value as Json, json};
use stav::Value;

use crate::chrome::ChromeSpan;
use crate::session_effects::SessionAction;
use crate::slots::{self, SlotItem, SlotName, SlotSpec};

/// The longest text a handler may return in one field.
pub const TEXT_BYTES: usize = 1024 * 1024;

/// The shortest interval of a repeating timer.
const MIN_INTERVAL: Duration = Duration::from_millis(50);

/// One effect a handler returned.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// Insert text into the prompt draft of the client that ran the
    /// command.
    Insert(String),
    /// Show text to the client that ran the command.
    Show(String),
    /// Ask for something, and go on with what `next` returns for the
    /// answer.
    Request {
        /// What to ask for.
        request: Request,
        /// What takes the answer.
        next: Next,
    },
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
    /// Offer something the user could type.
    Offer(Offer),
    /// Keep a value between runs of kage, or drop it with `None`.
    Store {
        /// The name of the value.
        name: String,
        /// The value.
        value: Option<String>,
    },
    /// Keep a value with the session, or drop it with `None`.
    Keep {
        /// The name of the value.
        name: String,
        /// The value.
        value: Option<String>,
    },
    /// Show a field on the line that closes the turn.
    TurnField {
        /// What the package calls it.
        name: String,
        /// What it shows, or empty to remove it.
        text: String,
    },
    /// Write a file of the project.
    WriteFile {
        /// Where, from the project directory.
        path: String,
        /// The whole content.
        text: String,
    },
    /// Lay out a slot, or restore it with `None`.
    Slot {
        /// The slot.
        slot: SlotName,
        /// What it shows.
        spec: Option<SlotSpec>,
    },
    /// Restart an MCP server of the session before its next run.
    RestartMcp(String),
}

/// What a package asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// A dialog on the client that ran the command.
    Dialog {
        /// `ui.select`, `ui.confirm`, `ui.input` or `ui.editor`.
        kind: &'static str,
        /// The fields of the dialog, as [`ui`](crate::ui) reads them.
        payload: Json,
    },
    /// The option values by name.
    Options,
    /// The names of the themes.
    Themes,
    /// The style of a highlight group, with its links followed.
    Highlight(String),
    /// Something about the sessions.
    Session(SessionAction),
    /// A variable of the session's environment.
    Env(String),
    /// Every value the package keeps.
    Store,
    /// Every value the package keeps with the session.
    SessionStore,
    /// The current time.
    Clock,
    /// The text of a file of the project.
    File(String),
    /// The response of a web server.
    Http(Http),
    /// The output of a program.
    Run(Program),
}

/// Something a completion source offers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Offer {
    /// The text to type.
    pub value: String,
    /// What the popup shows, or empty for the value.
    pub label: String,
    /// What the popup shows beside it.
    pub detail: String,
    /// The end of the text before the cursor that the value replaces.
    /// `None` is its last word.
    pub replaces: Option<String>,
}

/// The function that takes the answer to a [`Request`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Next {
    /// Its address in the package.
    pub address: String,
    /// Text the package hands to itself.
    pub state: String,
}

/// A request to a web server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Http {
    /// Where to.
    pub url: url::Url,
    /// The method, in capitals.
    pub method: String,
    /// The headers, by name.
    pub headers: Vec<(String, String)>,
    /// The body, which is not sent when empty.
    pub body: String,
    /// How long the whole request may take.
    pub timeout: Duration,
}

/// A program to start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    /// Its name on the `PATH`, or its full path.
    pub program: String,
    /// Its arguments.
    pub args: Vec<String>,
    /// What it reads from its standard input.
    pub stdin: String,
    /// How long it may run.
    pub timeout: Duration,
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
        "offer" => Effect::Offer(Offer {
            value: fields.text("value")?,
            label: fields.line("label")?,
            detail: fields.line("detail")?,
            replaces: match fields.get("replaces")? {
                Value::Str(text) => Some(text.clone()),
                _ => None,
            },
        }),
        "store" => Effect::Store {
            name: fields.line("name")?,
            value: Some(fields.text("value")?),
        },
        "forget" => Effect::Store {
            name: fields.line("name")?,
            value: None,
        },
        "session_store" => Effect::Keep {
            name: fields.line("name")?,
            value: Some(fields.text("value")?),
        },
        "session_forget" => Effect::Keep {
            name: fields.line("name")?,
            value: None,
        },
        "turn_field" => Effect::TurnField {
            name: fields.line("name")?,
            text: fields.line("text")?,
        },
        "write_file" => Effect::WriteFile {
            path: fields.line("path")?,
            text: fields.text("text")?,
        },
        "set_slot" => {
            let slot = fields.slot()?;
            let spec = Some(slot_spec(slot, fields.list("rows")?)?);
            Effect::Slot { slot, spec }
        }
        "clear_slot" => Effect::Slot {
            slot: fields.slot()?,
            spec: None,
        },
        "restart_mcp" => Effect::RestartMcp(fields.line("server")?),
        _ => match fields.request()? {
            Some(request) => Effect::Request {
                request,
                next: Next {
                    address: fields.line("next")?,
                    state: fields.text("state")?,
                },
            },
            None => Effect::Session(fields.session()?),
        },
    })
}

/// The longest a request to a server may take.
const HTTP_LIMIT: i64 = 300;

/// The longest a program may run.
const RUN_LIMIT: i64 = 3600;

const METHODS: [&str; 6] = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"];

/// How many rows the footer shows at most.
const FOOTER_ROWS: usize = 4;

/// The spec of `slot` that shows `rows`.
fn slot_spec(slot: SlotName, rows: &[Value]) -> Result<SlotSpec, String> {
    let mut rows = rows.iter().map(slot_row).collect::<Result<Vec<_>, _>>()?;
    let limit = match slot {
        SlotName::Start => {
            if rows.iter().any(|row| !row.right.is_empty()) {
                return Err("set_slot: `start` has no right side".to_owned());
            }
            return Ok(SlotSpec {
                lines: rows.into_iter().flat_map(|row| row.left).collect(),
                ..SlotSpec::default()
            });
        }
        SlotName::Footer => FOOTER_ROWS,
        _ => 1,
    };
    if rows.len() > limit {
        let slot = slot.name();
        return Err(format!("set_slot: `{slot}` shows at most {limit} rows"));
    }
    Ok(match slot {
        SlotName::Footer => SlotSpec {
            rows,
            ..SlotSpec::default()
        },
        _ => rows.pop().unwrap_or_default(),
    })
}

fn slot_row(value: &Value) -> Result<SlotSpec, String> {
    let Value::Struct { fields, .. } = value else {
        return Err("set_slot: not a row".to_owned());
    };
    let fields = Fields {
        effect: "set_slot",
        fields,
    };
    let items = |side| {
        let items = fields.list(side)?.iter().map(slot_item);
        items.collect::<Result<Vec<_>, _>>()
    };
    Ok(SlotSpec {
        left: items("left")?,
        right: items("right")?,
        sep: fields.line("sep")?,
        ..SlotSpec::default()
    })
}

fn slot_item(value: &Value) -> Result<SlotItem, String> {
    let Value::Variant { name, fields, .. } = value else {
        return Err("set_slot: not an item".to_owned());
    };
    let fields = Fields {
        effect: name,
        fields: fields.as_deref().unwrap_or_default(),
    };
    if name == "segment" {
        let name = fields.line("name")?;
        return slots::builtin(&name)
            .map(SlotItem::Builtin)
            .ok_or_else(|| format!("segment: kage has no component `{name}`"));
    }
    Ok(SlotItem::Text(ChromeSpan {
        text: fields.line("text")?,
        hl: fields.filled("hl")?,
        fg: fields.filled("fg")?,
        bg: fields.filled("bg")?,
        bold: fields.flag("bold")?,
        dim: fields.flag("dim")?,
        italic: fields.flag("italic")?,
        underline: fields.flag("underline")?,
    }))
}

/// The kind and the payload of the dialog a package describes.
fn dialog(value: &Value) -> Result<(&'static str, Json), String> {
    let Value::Variant { name, fields, .. } = value else {
        return Err("ask: not a dialog".to_owned());
    };
    let fields = Fields {
        effect: name,
        fields: fields.as_deref().unwrap_or_default(),
    };
    let title = fields.line("title")?;
    Ok(match name.as_str() {
        "pick" => {
            let choices = fields.list("choices")?;
            if choices.is_empty() {
                return Err("pick: there is nothing to choose from".to_owned());
            }
            let items = choices.iter().map(choice).collect::<Result<Vec<_>, _>>()?;
            ("ui.select", json!({ "title": title, "items": items }))
        }
        "confirm" => {
            let message = fields.text("message")?;
            ("ui.confirm", json!({ "title": title, "message": message }))
        }
        "prompt" => {
            let placeholder = fields.filled("placeholder")?;
            (
                "ui.input",
                json!({ "title": title, "placeholder": placeholder }),
            )
        }
        "edit" => {
            let prefill = Some(fields.text("text")?).filter(|text| !text.is_empty());
            ("ui.editor", json!({ "title": title, "prefill": prefill }))
        }
        other => return Err(format!("unknown dialog `{other}`")),
    })
}

fn choice(value: &Value) -> Result<Json, String> {
    let Value::Struct { fields, .. } = value else {
        return Err("pick: not a choice".to_owned());
    };
    let fields = Fields {
        effect: "pick",
        fields,
    };
    let label = fields.line("label")?;
    let value = match fields.text("value")? {
        value if value.is_empty() => label.clone(),
        value => value,
    };
    let mut item = json!({ "label": label, "value": value });
    if let Some(detail) = fields.filled("detail")? {
        item["detail"] = json!(detail);
    }
    Ok(item)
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

    /// The request this effect makes, or `None` when it makes none.
    fn request(&self) -> Result<Option<Request>, String> {
        Ok(Some(match self.effect {
            "ask" => {
                let (kind, payload) = dialog(self.get("dialog")?)?;
                Request::Dialog { kind, payload }
            }
            "read_options" => Request::Options,
            "read_themes" => Request::Themes,
            "read_highlight" => Request::Highlight(self.line("group")?),
            "read_sessions" => Request::Session(SessionAction::ReadSessions),
            "read_entries" => Request::Session(SessionAction::ReadEntries),
            "read_usage" => Request::Session(SessionAction::ReadUsage),
            "read_env" => Request::Env(self.line("name")?),
            "read_store" => Request::Store,
            "read_session_store" => Request::SessionStore,
            "read_clock" => Request::Clock,
            "read_file" => Request::File(self.line("path")?),
            "http" => Request::Http(self.http()?),
            "run" => Request::Run(Program {
                program: self.line("program")?,
                args: self
                    .list("args")?
                    .iter()
                    .map(|arg| match arg {
                        Value::Str(arg) => Ok(arg.clone()),
                        _ => Err("run: `args` holds texts".to_owned()),
                    })
                    .collect::<Result<_, _>>()?,
                stdin: self.text("stdin")?,
                timeout: self.seconds("timeout_secs", RUN_LIMIT)?,
            }),
            _ => return Ok(None),
        }))
    }

    fn http(&self) -> Result<Http, String> {
        let url = self.line("url")?;
        let url: url::Url = url.parse().map_err(|e| format!("http: `{url}`: {e}"))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(format!("http: `{url}` is not a web address"));
        }
        let method = self.line("method")?;
        if !METHODS.contains(&method.as_str()) {
            let known = METHODS.join(", ");
            return Err(format!("http: `method` is one of {known}"));
        }
        let Value::Map(headers) = self.get("headers")? else {
            return Err("http: `headers` is not a map".to_owned());
        };
        let headers = headers.iter().map(|(name, value)| match value {
            Value::Str(value) => Ok((name.clone(), value.clone())),
            _ => Err("http: `headers` holds texts".to_owned()),
        });
        Ok(Http {
            url,
            method,
            headers: headers.collect::<Result<_, _>>()?,
            body: self.text("body")?,
            timeout: self.seconds("timeout_secs", HTTP_LIMIT)?,
        })
    }

    fn seconds(&self, name: &str, limit: i64) -> Result<Duration, String> {
        match self.get(name)? {
            Value::Int(secs) if (1..=limit).contains(secs) => {
                Ok(Duration::from_secs(secs.unsigned_abs()))
            }
            _ => Err(format!("{}: `{name}` is 1 to {limit}", self.effect)),
        }
    }

    /// One line of text, or `None` when it is empty.
    fn filled(&self, name: &str) -> Result<Option<String>, String> {
        self.line(name)
            .map(|text| (!text.is_empty()).then_some(text))
    }

    fn flag(&self, name: &str) -> Result<bool, String> {
        Ok(matches!(self.get(name)?, Value::Bool(true)))
    }

    fn list(&self, name: &str) -> Result<&[Value], String> {
        match self.get(name)? {
            Value::List(items) => Ok(items),
            _ => Err(format!("{}: `{name}` is not a list", self.effect)),
        }
    }

    fn slot(&self) -> Result<SlotName, String> {
        let name = self.line("slot")?;
        SlotName::parse(&name).ok_or_else(|| format!("{}: no slot `{name}`", self.effect))
    }

    fn style(&self) -> Result<HlSpec, String> {
        Ok(HlSpec {
            fg: self.filled("fg")?,
            bg: self.filled("bg")?,
            bold: self.flag("bold")?,
            italic: self.flag("italic")?,
            underline: self.flag("underline")?,
            dim: self.flag("dim")?,
            reverse: self.flag("reverse")?,
            link: self.filled("link")?,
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
                trigger_turn: self.flag("trigger_turn")?,
            },
            "compact" => SessionAction::Compact,
            other => return Err(format!("unknown effect `{other}`")),
        })
    }
}

//! Tools packages declare for the model.
//!
//! A tool's handler is pure like every other. It takes the call's input
//! as JSON text and answers with a [`Step`]: the result, a failure, or
//! calls of other tools together with the function that continues once
//! they answered. The host makes those calls through
//! [`ToolContext::call_tool`], so each one passes the user's permission
//! rules like a call of the model.

use std::sync::Arc;
use std::time::Instant;

use kage_core::{Risk, ToolOutput, ToolUpdate};
use kage_tools::{ExecMode, Tool, ToolContext, ToolError};
use serde_json::{Value as Json, json};
use stav::Value;

use super::{HANDLER_BUDGET, Running, Shared};
use crate::effects::TEXT_BYTES;

/// How many times one call may ask for other tools.
const ROUNDS: usize = 64;

/// How many tools one round may call.
const CALLS: usize = 32;

/// What a package declares about a tool.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolDecl {
    /// The name the model calls it by.
    pub name: String,
    /// What the model reads about it.
    pub description: String,
    /// The JSON schema of its input.
    pub schema: Json,
    /// What the permission rules treat it as.
    pub risk: Risk,
    /// Whether it may run beside other tools.
    pub parallel: bool,
    /// Whether it takes the place of the kage tool with its name.
    pub replaces: bool,
    /// The function that handles a call.
    pub handler: String,
}

/// A declared tool of a loaded package.
pub(super) struct PackageTool {
    pub(super) shared: Arc<Shared>,
    /// Lets an agent that still has the tool use it after a reload.
    #[expect(dead_code, reason = "held so the packages stay at work")]
    pub(super) running: Arc<Running>,
    pub(super) package: usize,
    pub(super) decl: ToolDecl,
}

impl std::fmt::Debug for PackageTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PackageTool")
            .field("decl", &self.decl)
            .finish_non_exhaustive()
    }
}

impl Tool for PackageTool {
    fn name(&self) -> &str {
        &self.decl.name
    }

    fn description(&self) -> &str {
        &self.decl.description
    }

    fn schema(&self) -> Json {
        self.decl.schema.clone()
    }

    fn risk(&self) -> Risk {
        self.decl.risk
    }

    fn execution_mode(&self) -> Option<ExecMode> {
        Some(if self.decl.parallel {
            ExecMode::Parallel
        } else {
            ExecMode::Sequential
        })
    }

    fn execute(&self, input: Json, cx: &ToolContext<'_>) -> Result<ToolOutput, ToolError> {
        let mut address = self.decl.handler.clone();
        let mut args = vec![Value::Str(input.to_string())];
        for _ in 0..ROUNDS {
            if cx.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let deadline = Instant::now() + HANDLER_BUDGET;
            let step = self.shared.packages[self.package]
                .call_with(&address, args, deadline)
                .and_then(|value| step(&value))
                .map_err(ToolError::Other)?;
            let next = match step {
                Step::Done(output) => return Ok(output),
                Step::Call(next) => next,
            };
            if !next.status.is_empty() {
                cx.update(ToolUpdate {
                    content: next.status,
                    structured: None,
                });
            }
            let mut answers = Vec::with_capacity(next.calls.len());
            for (tool, input) in next.calls {
                answers.push(answer(cx, &tool, input)?);
            }
            address = next.address;
            args = vec![Value::Str(next.state), Value::List(answers)];
        }
        Err(ToolError::Other(format!(
            "the tool asked for other tools more than {ROUNDS} times"
        )))
    }
}

/// Call `tool` and wrap what it returned as the `Answer` the handler
/// continues with. Only a cancelled call ends the whole tool.
fn answer(cx: &ToolContext<'_>, tool: &str, input: Json) -> Result<Value, ToolError> {
    let (name, fields) = match cx.call_tool(tool, input) {
        Err(ToolError::Cancelled) => return Err(ToolError::Cancelled),
        Ok(output) if !output.is_error => {
            let detail = output.structured.map(|detail| detail.to_string());
            let detail = detail.unwrap_or_else(|| "{}".to_owned());
            ("ok", vec![("text", output.text), ("detail", detail)])
        }
        Ok(output) => ("failed", vec![("error", output.text)]),
        Err(error) => ("failed", vec![("error", error.to_string())]),
    };
    let fields = fields
        .into_iter()
        .map(|(name, text)| (name.to_owned(), Value::Str(text)))
        .collect();
    Ok(Value::Variant {
        ty: "Answer".to_owned(),
        name: name.to_owned(),
        fields: Some(fields),
    })
}

/// What a tool handler answered.
#[derive(Debug, PartialEq)]
enum Step {
    /// The result the model reads.
    Done(ToolOutput),
    /// Other tools to call first.
    Call(Next),
}

/// The calls a handler asks for and how it continues.
#[derive(Debug, PartialEq)]
struct Next {
    calls: Vec<(String, Json)>,
    state: String,
    address: String,
    status: String,
}

fn step(value: &Value) -> Result<Step, String> {
    let Value::Variant { name, fields, .. } = value else {
        return Err("the handler did not return a tool reply".to_owned());
    };
    let fields = fields.as_deref().unwrap_or_default();
    let text = |name| field_text(fields, name);
    Ok(match name.as_str() {
        "done" => {
            let detail: Json = serde_json::from_str(&text("detail")?)
                .map_err(|error| format!("done: `detail` is not JSON: {error}"))?;
            Step::Done(ToolOutput {
                text: text("text")?,
                structured: (detail != json!({})).then_some(detail),
                ..ToolOutput::default()
            })
        }
        "fail" => Step::Done(ToolOutput {
            is_error: true,
            text: text("error")?,
            ..ToolOutput::default()
        }),
        "call" => {
            let calls = match fields.iter().find(|(key, _)| key == "calls") {
                Some((_, Value::List(calls))) if calls.len() <= CALLS => calls,
                _ => return Err(format!("call: more than {CALLS} calls at once")),
            };
            Step::Call(Next {
                calls: calls.iter().map(call).collect::<Result<_, _>>()?,
                state: text("state")?,
                address: text("next")?,
                status: text("status")?,
            })
        }
        other => return Err(format!("unknown tool reply `{other}`")),
    })
}

fn call(value: &Value) -> Result<(String, Json), String> {
    let Value::Struct { fields, .. } = value else {
        return Err("call: not a tool call".to_owned());
    };
    let tool = field_text(fields, "tool")?;
    let input = serde_json::from_str(&field_text(fields, "input")?)
        .map_err(|error| format!("call `{tool}`: `input` is not JSON: {error}"))?;
    Ok((tool, input))
}

fn field_text(fields: &[(String, Value)], name: &str) -> Result<String, String> {
    match fields.iter().find(|(key, _)| key == name) {
        Some((_, Value::Str(text))) if text.len() <= TEXT_BYTES => Ok(text.clone()),
        _ => Err(format!("`{name}` is missing or too long")),
    }
}

/// The JSON schema of a tool that takes `params`.
pub(crate) fn schema(params: &[Param]) -> Json {
    let properties: serde_json::Map<String, Json> = params
        .iter()
        .map(|param| (param.name.clone(), param.schema()))
        .collect();
    let required: Vec<&str> = params
        .iter()
        .filter(|param| !param.optional)
        .map(|param| param.name.as_str())
        .collect();
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

/// One parameter of a declared tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Param {
    pub(crate) name: String,
    /// A JSON schema type, or `list` for a list of strings.
    pub(crate) kind: String,
    pub(crate) description: String,
    pub(crate) values: Vec<String>,
    pub(crate) optional: bool,
}

impl Param {
    fn schema(&self) -> Json {
        let mut schema = match self.kind.as_str() {
            "list" => json!({ "type": "array", "items": { "type": "string" } }),
            kind => json!({ "type": kind }),
        };
        if !self.description.is_empty() {
            schema["description"] = json!(self.description);
        }
        if !self.values.is_empty() {
            schema["enum"] = json!(self.values);
        }
        schema
    }
}

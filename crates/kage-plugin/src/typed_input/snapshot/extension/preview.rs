pub mod dispatch;
pub mod state;

use std::time::Instant;

use stav::{Arg, CallOptions, Program, Value};

use super::super::EXTENSIONS;
use super::{
    CancelToken, Capability, ConsentV1, InputError, Registration, invalid, limits, prepare,
    signature,
};

const INPUT_BYTES: usize = 512;
const OUTPUT_BYTES: usize = 640;

/// An offline package with the exact handlers checked against its captured
/// program. It owns no live session and cannot apply its results.
///
/// Calls are synchronous. Supply the event's absolute deadline and token.
/// Stav checks these between evaluation steps. A stopped preview returns an
/// error, not a partial result. This is not a hard real-time guarantee or
/// a bound on package preparation.
pub struct Prepared {
    registration: Registration,
    program: Program,
}

/// Inert, untrusted text from a single checked handler. This is not evidence
/// of live consent, intent or a current owner. Never log the text.
#[derive(Clone, Debug, PartialEq)]
pub struct Proposal {
    /// Package name from the checked manifest.
    pub owner: String,
    /// Captured revision of that package.
    pub revision: [u8; 32],
    /// The requested operation, not permission to perform it.
    pub kind: Capability,
    /// A proposed insertion or quiet badge, at most 640 UTF-8 bytes.
    pub text: String,
}

impl Prepared {
    /// The immutable registration checked with this exact program.
    /// Identifies commands for an inactive keymap without granting access.
    #[must_use]
    pub fn registration(&self) -> &Registration {
        &self.registration
    }

    /// Check the package exactly as `check` does and retain the
    /// associated program for offline previews without rereading sources.
    ///
    /// # Errors
    ///
    /// Returns the same source, metadata and handler errors as `check`.
    pub fn new(consent: &ConsentV1<'_>, reserved: &[&str]) -> Result<Self, InputError> {
        let (registration, program) = prepare(consent, reserved)?;
        Ok(Self {
            registration,
            program,
        })
    }

    /// Preview one explicit local command on up to 512 UTF-8 bytes. It can
    /// propose at most one draft insertion. The absolute deadline and token
    /// apply during evaluation and are checked again before returning.
    ///
    /// # Errors
    ///
    /// Rejects an unknown command, a stopped or failed call, excessive
    /// input or any invalid or oversized result.
    pub fn preview_command(
        &self,
        name: &str,
        input: &str,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<Option<Proposal>, InputError> {
        active(deadline, cancel)?;
        if input.len() > INPUT_BYTES {
            return Err(invalid("preview-input-limit"));
        }
        let address = self
            .registration
            .commands
            .get(name)
            .ok_or_else(|| invalid("preview-command"))?;
        self.evaluate(
            address,
            Capability::DraftInsert,
            Value::Str(input.to_owned()),
            deadline,
            cancel,
        )
    }

    /// Ask the named key observer for one verdict on `key`, the key in
    /// host notation. True only when the handler returned a consuming
    /// effect; every other verdict, an empty list, a failed call or a
    /// stopped or expired call passes the key through.
    ///
    /// # Errors
    ///
    /// Rejects an unknown observer, excessive input or an invalid
    /// result. A refused call is a pass-through, never a swallowed key.
    pub fn observe_key(
        &self,
        name: &str,
        key: &str,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<bool, InputError> {
        active(deadline, cancel)?;
        if key.len() > INPUT_BYTES {
            return Err(invalid("preview-input-limit"));
        }
        let address = self
            .registration
            .declarations
            .observers
            .iter()
            .find(|decl| {
                decl.name == name || format!("{}.{}", self.registration.owner, decl.name) == name
            })
            .and_then(|decl| decl.handler.as_deref())
            .ok_or_else(|| invalid("preview-observer"))?;
        active(deadline, cancel)?;
        let handler = self
            .program
            .function_dyn(address, &signature(Capability::ObserveKeys))
            .map_err(|_| invalid("handler-signature"))?;
        let mut options = CallOptions::default();
        options.limits = limits();
        options.deadline = Some(deadline);
        options.cancel = Some(cancel);
        let result = handler.call(&options, vec![Arg::Value(Value::Str(key.to_owned()))]);
        active(deadline, cancel)?;
        let value = result.map_err(|_| invalid("preview-call"))?;
        let consumed = match &value {
            Value::List(items) => items
                .iter()
                .any(|item| matches!(item, Value::Variant { name, .. } if name == "consume")),
            _ => return Err(invalid("preview-output")),
        };
        active(deadline, cancel)?;
        Ok(consumed)
    }

    /// Preview up to four distinct borrowed packages in order. Each finish handler
    /// can propose one single-line badge without control characters. Absent
    /// handlers and empty lists contribute nothing. The entire batch shares
    /// one deadline and token, and can contain at most 2,560 bytes of text.
    ///
    /// # Errors
    ///
    /// Rejects duplicate package names ignoring ASCII case, excessive
    /// packages, a stopped or failed call, or an invalid or oversized result.
    /// No part of a rejected batch is returned.
    pub fn preview_finish(
        packages: &[&Self],
        count: i64,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<Vec<Proposal>, InputError> {
        active(deadline, cancel)?;
        Self::check_packages(packages)?;
        let mut batch = Vec::new();
        for (index, package) in packages.iter().enumerate() {
            let Some(address) = &package.registration.on_finish else {
                continue;
            };
            let result = package
                .evaluate(
                    address,
                    Capability::SessionStatus,
                    Value::Int(count),
                    deadline,
                    cancel,
                )
                .map_err(|error| InputError::unlocated(error.code(), index))?;
            if let Some(proposal) = result {
                batch.push(proposal);
            }
        }
        active(deadline, cancel)?;
        Ok(batch)
    }

    fn check_packages(packages: &[&Self]) -> Result<(), InputError> {
        if packages.len() > EXTENSIONS {
            return Err(invalid("preview-package-limit"));
        }
        for (index, package) in packages.iter().enumerate() {
            if packages[..index].iter().any(|other| {
                other
                    .registration
                    .owner
                    .eq_ignore_ascii_case(&package.registration.owner)
            }) {
                return Err(InputError::unlocated("preview-duplicate-owner", index));
            }
        }
        Ok(())
    }

    fn evaluate(
        &self,
        address: &str,
        kind: Capability,
        input: Value,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<Option<Proposal>, InputError> {
        active(deadline, cancel)?;
        let handler = self
            .program
            .function_dyn(address, &signature(kind))
            .map_err(|_| invalid("handler-signature"))?;
        let mut options = CallOptions::default();
        options.limits = limits();
        options.deadline = Some(deadline);
        options.cancel = Some(cancel);
        let result = handler.call(&options, vec![Arg::Value(input)]);
        active(deadline, cancel)?;
        let value = result.map_err(|_| invalid("preview-call"))?;
        let proposal = decode(&value, kind)?.map(|text| Proposal {
            owner: self.registration.owner.clone(),
            revision: self.registration.revision,
            kind,
            text: text.to_owned(),
        });
        active(deadline, cancel)?;
        Ok(proposal)
    }
}

fn active(deadline: Instant, cancel: &CancelToken) -> Result<(), InputError> {
    if cancel.is_cancelled() {
        Err(invalid("preview-cancelled"))
    } else if Instant::now() >= deadline {
        Err(invalid("preview-deadline"))
    } else {
        Ok(())
    }
}

fn decode(value: &Value, kind: Capability) -> Result<Option<&str>, InputError> {
    let malformed = || invalid("preview-output");
    let Value::List(values) = value else {
        return Err(malformed());
    };
    if values.is_empty() {
        return Ok(None);
    }
    let [
        Value::Variant {
            ty,
            name,
            fields: Some(fields),
        },
    ] = values.as_slice()
    else {
        return Err(malformed());
    };
    let [(key, Value::Str(text))] = fields.as_slice() else {
        return Err(malformed());
    };
    let expected = match kind {
        Capability::DraftInsert => ("CommandEffect", "insert"),
        Capability::SessionStatus => ("StatusEffect", "badge"),
        // An observer verdict never reaches this decode; the
        // consume list is read in `observe_key` directly.
        Capability::ObserveKeys => ("KeyEffect", "consume"),
    };
    if (ty.as_str(), name.as_str()) != expected || key != "text" {
        return Err(malformed());
    }
    if text.len() > OUTPUT_BYTES {
        return Err(invalid("preview-output-limit"));
    }
    if kind == Capability::SessionStatus
        && text.contains(|c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err(malformed());
    }
    Ok(Some(text))
}

#[cfg(test)]
mod tests;

//! What the retired plugin API could be granted. Old packages and
//! configs still name these, and the inventory reads them to say how
//! each one converts.

/// One capability of the retired plugin API.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Capability {
    /// Read session entries and switch or fork sessions.
    SessionWrite,
    /// Start processes.
    Exec,
    /// Read environment variables.
    Env,
    /// Make HTTP requests.
    Net,
    /// Call cryptographic primitives.
    Crypto,
    /// See and rewrite conversation and prompt text.
    Context,
    /// Register a model provider.
    Provider,
    /// Write files under the working directory.
    FsWrite,
}

impl Capability {
    /// Every capability, in declaration order.
    pub(crate) const ALL: &[Capability] = &[
        Self::SessionWrite,
        Self::Exec,
        Self::Env,
        Self::Net,
        Self::Crypto,
        Self::Context,
        Self::Provider,
        Self::FsWrite,
    ];

    /// The capability called `raw`.
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "session_write" => Ok(Self::SessionWrite),
            "exec" => Ok(Self::Exec),
            "env" => Ok(Self::Env),
            "net" => Ok(Self::Net),
            "crypto" => Ok(Self::Crypto),
            "context" => Ok(Self::Context),
            "provider" => Ok(Self::Provider),
            "fs_write" => Ok(Self::FsWrite),
            other => Err(format!(
                "unknown capability {other:?} (known: {})",
                Self::ALL
                    .iter()
                    .map(|c| c.name())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    /// The name configs and packages spell.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::SessionWrite => "session_write",
            Self::Exec => "exec",
            Self::Env => "env",
            Self::Net => "net",
            Self::Crypto => "crypto",
            Self::Context => "context",
            Self::Provider => "provider",
            Self::FsWrite => "fs_write",
        }
    }
}

//! Error type returned by the plugin runtime.

/// Anything that can go wrong loading or running a plugin.
#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    /// Plugin configuration was invalid - e.g. a capability grant
    /// named a capability that does not exist.
    #[error("plugin config error: {0}")]
    Config(String),
    /// A dialog request does not have the expected shape.
    #[error("plugin dialog error: {0}")]
    Dialog(String),
    /// An option name or value was rejected.
    #[error("{0}")]
    Option(#[from] kage_core::options::OptionError),
    /// A theme did not load.
    #[error("{0}")]
    Theme(String),
}

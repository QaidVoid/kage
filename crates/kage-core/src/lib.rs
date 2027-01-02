//! Core types, events, configuration, and errors shared across the workspace.
//!
//! Layering: workspace leaf; depends on no other `kage-*` crate.

pub mod agent_report;
pub mod agents;
pub mod audio;
mod body_file;
pub mod build;
pub mod cancel;
pub mod catalog_url;
pub mod config;
pub mod cost_status;
pub mod data;
pub mod diff;
pub mod display;
pub mod environment;
pub mod error;
pub mod event;
pub mod fsutil;
pub mod highlight;
pub mod image;
pub mod keymap;
pub mod message;
pub mod modality;
pub mod model_id;
pub mod options;
pub mod permissions;
pub mod protocol;
pub mod reaper;
pub mod resource_block;
pub mod risk;
pub mod secrets;
pub mod skills;
pub mod sse;
pub mod sync;
pub mod templates;
pub mod thinking;
pub mod tool_output;
pub mod tool_spec;
pub mod tools_config;
pub mod trust;
pub mod user_text;

pub use agents::{AgentDef, AgentDefs, AgentError, AgentSource, load_agent_file, load_agents_dir};
pub use cancel::{CancelFlag, CancelWatch};
pub use catalog_url::{
    CATALOG_URL, CATALOG_URL_ENV, LOGOS_PATH, catalog_origin, catalog_url, logo_url,
};
pub use config::{
    AgentsConfig, Config, KeybindingsConfig, PluginsConfig, ProviderConfig, UiConfig,
};
pub use cost_status::CostStatus;
pub use error::{Error, Result};
pub use event::{
    LoopError, LoopEvent, ModelCost, RateLimit, ReplyStats, StopReason, TokenCost, TokenUsage,
    ToolMedia, ToolOutput, ToolUpdate,
};
pub use message::{
    Content, MediaSource, Message, MessageId, Prompt, Role, ThinkingSignature, ToolCallId,
    ToolResultParts, is_agent_result, tool_results,
};
pub use modality::{Modalities, Modality};
pub use model_id::{canonical_model, qualify_model, split_model};
pub use protocol::SessionId;
pub use risk::Risk;
pub use skills::{Skill, SkillError, load_skill_file, load_skills_dir};
pub use templates::{
    Template, TemplateError, load_template_file, load_templates_dir, render_template,
};
pub use thinking::{Effort, Efforts, REASONING_FIELDS, Reasoning, ReasoningField, ThinkingLevel};
pub use tool_output::{Keep, MAX_STRUCTURED_BYTES, OutputLimits};
pub use tool_spec::ToolSpec;

#[cfg(test)]
pub(crate) mod test_support {
    use std::error::Error;
    use std::path::Path;

    /// What a test that reads and writes files returns.
    pub(crate) type Tested<T = ()> = Result<T, Box<dyn Error>>;

    /// Runs `test` with an empty home directory, which it gets the path
    /// of. Settings are in `config` and state is in `state` there.
    ///
    /// Tests that change the environment take turns, here and in
    /// [`temp_env`].
    pub(crate) fn in_home(test: impl FnOnce(&Path) -> Tested) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let vars = [
            ("HOME", Some(root.clone())),
            ("XDG_CONFIG_HOME", Some(root.join("config"))),
            ("XDG_STATE_HOME", Some(root.join("state"))),
        ];
        temp_env::with_vars(vars, || test(&root)).unwrap();
    }
}

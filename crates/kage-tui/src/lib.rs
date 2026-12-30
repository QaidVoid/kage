//! Modal raw-view terminal UI with differential rendering.
//!
//! Layering: depends on `kage-core`, `kage-loop`, and `kage-plugin`.

pub mod app;
pub mod buffer;
pub mod cmdline;
pub mod cmdparse;
pub mod command;
pub mod error;
pub mod events;
pub mod hostlog;
pub mod image;
pub mod input;
pub mod keymap;
pub mod layout;
pub mod markdown;
pub mod opaque;
pub mod overlay;
pub mod picker;
pub mod store;
pub mod syntax;
pub mod terminal;
pub mod theme;
pub mod toast;
pub mod transcript;
pub mod usage;
pub mod view;

pub use app::{
    AcpFeed, AcpUpdate, AgentLoader, App, AppExit, OptionSetter, PermissionDecision, PluginDialog,
    RunRequest, SessionLister, StoredAgent,
};
pub use buffer::{Block, Buffer};
pub use cmdline::{CommandLine, CommandLineEvent};
pub use cmdparse::{
    Completion, Completions, EmptyResolver, ParseError, Resolver, complete, parse_input,
};
pub use command::{
    ArgSource, ArgSpec, ArgValue, CommandCategory, CommandSpec, ParsedArgs, find_builtin_command,
};
pub use error::TuiError;
pub use events::{
    SharedBuffer, ToolDurations, apply_loop_event, populate_from_history, shared_buffer,
    tool_durations,
};
pub use hostlog::notification_host_log;
pub use input::{HISTORY_MAX, InputAction, InputState, Mode, Pane};
pub use layout::{
    Heights, INPUT_CHROME_LINES, INPUT_CONTENT_MAX_LINES, INPUT_CONTENT_MIN_LINES, INPUT_MAX_LINES,
    INPUT_MIN_LINES, Regions, input_height_for, split,
};
pub use overlay::completion::AutocompleteItem;
pub use overlay::{OverlayAction, OverlayCtx, OverlayPicker, OverlayWidget, SessionNode};
pub use picker::{PickItem, pick};
pub use store::Store;
pub use terminal::Tui;
pub use theme::{Theme, current as current_theme, set_current as set_current_theme};
pub use toast::{
    DEFAULT_TOAST_DURATION, MAX_VISIBLE_TOASTS, SharedToasts, Toast, ToastKind, push_toast,
    shared_toasts,
};
pub use transcript::TranscriptScope;
pub use usage::{SessionUsage, SharedSessionUsage, shared_session_usage};
pub use view::{
    AssistantBlockWidget, BlockFactory, BlockRenderer, BlockWidget, BuiltinKind, RenderCtx,
    SelectionState, StartInfo, StartKeys, StatusCtx, ThinkingBlockWidget, ToolPairBlockWidget,
    UserBlockWidget,
};

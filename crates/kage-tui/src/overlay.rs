//! In-TUI overlay surfaces.
//!
//! Modal overlays are interactive surfaces painted over the
//! conversation buffer: settings dialog, login dialog, agents
//! overlay, plugin picker. The inline completion band shares the same
//! [`OverlayWidget`] contract but is reserved in the layout above the
//! input instead of painted over the buffer. Every one of them
//! implements [`OverlayWidget`], the shared render/input contract the
//! App drives directly.
//!
//! Unlike the standalone [`crate::picker::pick`] (which owns the
//! terminal in raw mode for one-shot prompts like `kage auth login`),
//! these surfaces run *inside* the App's render loop: they draw into
//! a sub-rect using ratatui widgets, and consume key events through
//! the same path the rest of the App uses.
//!
//! The [`ApprovalPanel`] is the exception among the modal overlays:
//! it paints into the input region in place of the input box, never
//! over the conversation.

pub mod agents;
pub mod approval;
pub mod completion;
pub mod confirm;
pub mod context_menu;
pub mod editor;
pub mod help;
pub mod input;
pub mod ivy;
pub mod keys;
pub mod notifications;
pub mod picker;
pub mod question;
pub mod session_tree;
pub mod settings;
pub mod todo_list;
pub mod usage;
pub mod widget;

pub use agents::{AgentsRow, AgentsRowState};
pub use approval::{ApprovalOutcome, ApprovalPanel};
pub use completion::{
    CompletionAction, InputCompletion, file_completions, file_entries, prefix_before_cursor,
};
pub use confirm::{Choice, ConfirmOverlay};
pub use context_menu::{ContextAction, ContextMenu, ContextMenuOutcome};
pub use editor::EditorOverlay;
pub use help::HelpOverlay;
pub use input::InputOverlay;
pub use ivy::IvyPanel;
pub use keys::{BindingEdit, KeysOverlay};
pub use notifications::NotificationsOverlay;
pub use picker::OverlayPicker;
pub use session_tree::{SessionNode, SessionTreeOverlay, SessionTreeSource};
pub use settings::SettingsOverlay;
pub use todo_list::TodoListOverlay;
pub use widget::{OverlayAction, OverlayCtx, OverlayWidget};

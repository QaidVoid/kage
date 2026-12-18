use kage_core::keymap::{Keymap, Mapping, Mode, OWNER_DEFAULTS, Rhs, parse_keys};
use kage_plugin::{SlotItem, SlotName, SlotSpecs};

const TIPS: [&str; 8] = [
    "While kage works, enter queues a message and ctrl+x stops the run to send it now.",
    "Press up to pull a sent prompt back out of the queue and edit it.",
    "Press ctrl+f to search the conversation, then up and down to walk the matches.",
    "Press shift+enter for a newline, or ctrl+g to edit the prompt in $EDITOR.",
    "Press ctrl+o to fold the focused block, and alt+p or alt+n to move the focus.",
    "Start a prompt with ! to run a shell command. Type @ to complete a file path.",
    "Press ctrl+v to attach an image from the clipboard.",
    "/settings changes the theme, the editor style and more.",
];

pub(super) fn slots(tip: usize) -> SlotSpecs {
    let mut slots = SlotSpecs::default();
    let mut start = (*slots.get(SlotName::Start)).clone();
    if let Some(SlotItem::Text(span)) = start.lines.last_mut() {
        span.text = format!("Tip: {}", TIPS[tip % TIPS.len()]);
    }
    slots.set_spec(SlotName::Start, Some(start.into()));
    slots
}

type DefaultKey = (Mode, &'static str, &'static str, Option<i64>, &'static str);

const GENERAL: &[DefaultKey] = &[
    (
        Mode::Global,
        "<C-p>",
        "OpenModelPicker",
        None,
        "model picker",
    ),
    (
        Mode::Global,
        "<C-s>",
        "OpenSessionPicker",
        None,
        "session picker",
    ),
    (
        Mode::Global,
        "<F3>",
        "OpenJumpPicker",
        None,
        "jump to a message",
    ),
    (Mode::Global, "<F4>", "OpenIvyPicker", None, "file picker"),
    (Mode::Global, "<C-t>", "OpenAgents", None, "agents"),
    (
        Mode::Global,
        "<S-Tab>",
        "TogglePlanMode",
        None,
        "toggle plan mode",
    ),
    (
        Mode::Global,
        "<M-t>",
        "CycleThinkingLevel",
        None,
        "cycle thinking level",
    ),
    (
        Mode::Global,
        "<C-v>",
        "AttachClipboardImage",
        None,
        "attach image from clipboard",
    ),
    (
        Mode::Insert,
        "<Tab>",
        "QueuePrompt",
        None,
        "queue the prompt until the run ends",
    ),
    (
        Mode::Insert,
        "<C-x>",
        "SteerNow",
        None,
        "stop the run and send the prompt now",
    ),
    (
        Mode::Insert,
        "<C-f>",
        "BeginSearch",
        None,
        "search the conversation",
    ),
];

const CONVERSATION: &[DefaultKey] = &[
    (
        Mode::Insert,
        "<PageUp>",
        "Scroll",
        Some(-10),
        "scroll up ten lines",
    ),
    (
        Mode::Normal,
        "<PageUp>",
        "Scroll",
        Some(-10),
        "scroll up ten lines",
    ),
    (
        Mode::Insert,
        "<PageDown>",
        "Scroll",
        Some(10),
        "scroll down ten lines",
    ),
    (
        Mode::Normal,
        "<PageDown>",
        "Scroll",
        Some(10),
        "scroll down ten lines",
    ),
    (
        Mode::Insert,
        "<C-Up>",
        "Scroll",
        Some(-1),
        "scroll up one line",
    ),
    (
        Mode::Insert,
        "<C-Down>",
        "Scroll",
        Some(1),
        "scroll down one line",
    ),
    (Mode::Insert, "<C-Home>", "ScrollToTop", None, "jump to top"),
    (
        Mode::Insert,
        "<C-End>",
        "ScrollToBottom",
        None,
        "jump to bottom",
    ),
    (
        Mode::Insert,
        "<M-p>",
        "FocusPrev",
        None,
        "focus previous block",
    ),
    (Mode::Insert, "<M-n>", "FocusNext", None, "focus next block"),
    (Mode::Insert, "<C-n>", "FocusNext", None, "focus next block"),
];

const NORMAL_MODE: &[DefaultKey] = &[
    (Mode::Normal, ":", "BeginCommand", None, "command line"),
    (
        Mode::Normal,
        "/",
        "BeginSearch",
        None,
        "search the conversation",
    ),
    (Mode::Normal, "n", "SearchNext", None, "next search match"),
    (
        Mode::Normal,
        "N",
        "SearchPrev",
        None,
        "previous search match",
    ),
    (Mode::Normal, "?", "OpenHelp", None, "this reference"),
    (Mode::Normal, "[", "FocusPrev", None, "focus previous block"),
    (Mode::Normal, "]", "FocusNext", None, "focus next block"),
    (
        Mode::Normal,
        "<C-o>",
        "ToggleFold",
        None,
        "fold or unfold the focused block",
    ),
    (
        Mode::Normal,
        "zo",
        "ToggleFold",
        None,
        "fold or unfold the focused block",
    ),
    (
        Mode::Normal,
        "zc",
        "ToggleFold",
        None,
        "fold or unfold the focused block",
    ),
    (Mode::Normal, "zR", "UnfoldAll", None, "unfold all blocks"),
    (Mode::Normal, "zM", "FoldAll", None, "fold all blocks"),
    (
        Mode::Normal,
        "<C-w>",
        "CyclePane",
        None,
        "switch between input and conversation",
    ),
    (
        Mode::Normal,
        "gw",
        "CyclePane",
        None,
        "switch between input and conversation",
    ),
];

const CONVERSATION_PANE: &[DefaultKey] = &[
    (Mode::Buffer, "j", "Scroll", Some(1), "scroll down one line"),
    (
        Mode::Buffer,
        "<Down>",
        "Scroll",
        Some(1),
        "scroll down one line",
    ),
    (Mode::Buffer, "k", "Scroll", Some(-1), "scroll up one line"),
    (
        Mode::Buffer,
        "<Up>",
        "Scroll",
        Some(-1),
        "scroll up one line",
    ),
    (Mode::Buffer, "gg", "ScrollToTop", None, "jump to top"),
    (Mode::Buffer, "G", "ScrollToBottom", None, "jump to bottom"),
    (
        Mode::Buffer,
        "y",
        "Yank",
        None,
        "yank the selection or the focused block",
    ),
    (
        Mode::Buffer,
        "Y",
        "YankFocusedBlock",
        None,
        "yank the focused block",
    ),
    (
        Mode::Buffer,
        "v",
        "EnterVisual",
        None,
        "start a visual selection",
    ),
];

pub(super) fn keys() -> Keymap {
    let mut map = Keymap::new();
    for (group, bindings) in [
        ("general", GENERAL),
        ("conversation", CONVERSATION),
        ("normal mode", NORMAL_MODE),
        ("conversation pane", CONVERSATION_PANE),
    ] {
        for &(mode, lhs, name, arg, desc) in bindings {
            map.set(
                mode,
                parse_keys(lhs, "\\").expect("native default notation is valid"),
                Mapping {
                    rhs: Rhs::action(name, arg)
                        .expect("native default action and argument match the catalog"),
                    desc: Some(desc.into()),
                    group: Some(group.into()),
                    owner: OWNER_DEFAULTS.into(),
                },
            );
        }
    }
    map
}

use kage_core::keymap::{Keymap, Mapping, OWNER_DEFAULTS, Rhs, parse_keys};
use kage_plugin::registry::defaults::EMBEDDED_DEFAULTS;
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

/// The fallback keymap every session starts from: the embedded
/// default bindings, shared with the registry's built-in layer through
/// one table, in `_defaults.lua` map order.
pub(super) fn keys() -> Keymap {
    let mut map = Keymap::new();
    for row in EMBEDDED_DEFAULTS {
        map.set(
            row.mode,
            parse_keys(row.lhs, "\\").expect("native default notation is valid"),
            Mapping {
                rhs: Rhs::action(row.action, row.count)
                    .expect("native default action and argument match the catalog"),
                desc: Some(row.desc.into()),
                group: Some(row.group.into()),
                owner: OWNER_DEFAULTS.into(),
            },
        );
    }
    map
}

//! Per-kind block-widget registry for built-in and plugin renderers.
//!
//! The registry is the extensibility point plugin block renderers
//! plug into. It maps a [`Block`]'s
//! kind to a [`BlockFactory`] that produces a boxed [`BlockWidget`]
//! tailored to that block's data. Built-ins are registered at TUI
//! startup; plugins call [`BlockRenderer::set_custom`] to add a
//! widget for a `Block::Custom { kind: ... }` variant they own.
//!
//! `render_buffer` routes every block through
//! [`BlockRenderer::widget_for`] (or [`BlockRenderer::pair_widget_for`]
//! for merged tool blocks) and paints the resulting widget's `lines`.
//! Plugin overrides via `set_builtin` / `set_custom` are picked up
//! automatically.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};

use kage_core::sync::write;

use super::widget::BlockWidget;
use super::{
    AssistantBlockWidget, CompactionBlockWidget, CustomBlockWidget, ThinkingBlockWidget,
    ToolCallAloneBlockWidget, ToolPairBlockWidget, ToolResultAloneBlockWidget, UserBlockWidget,
};
use crate::buffer::Block;

/// Produces a per-render [`BlockWidget`] for a specific `Block`
/// instance. Factories are cheap to call - one allocation per block
/// per frame is fine for human-driven keystrokes.
///
/// Returns `None` when this factory cannot handle the supplied block
/// kind. The renderer treats `None` as "skip this block"; in
/// practice the registry only dispatches to factories whose kind
/// matches.
pub trait BlockFactory: Send + Sync {
    /// Construct a widget for `block`, or `None` if `block`'s kind
    /// is not handled.
    fn make(&self, block: &Block) -> Option<Box<dyn BlockWidget>>;

    /// Construct a widget for a tool `call` merged with its `result`.
    /// Only a factory registered under [`BuiltinKind::ToolPair`] is
    /// asked. The default handles no pairs.
    fn make_pair(&self, _call: &Block, _result: &Block) -> Option<Box<dyn BlockWidget>> {
        None
    }
}

/// Registry mapping block kinds to widget factories.
///
/// Built-in factories cover [`Block::User`], [`Block::Assistant`],
/// [`Block::Thinking`], and (when a paired result is present)
/// [`Block::ToolCall`]; the unpaired tool-call, standalone tool-
/// result, and custom paths fall through to the per-kind handlers
/// or the `set_custom` registry.
#[derive(Default)]
pub struct BlockRenderer {
    user: Option<Arc<dyn BlockFactory>>,
    assistant: Option<Arc<dyn BlockFactory>>,
    thinking: Option<Arc<dyn BlockFactory>>,
    tool_pair: Option<Arc<dyn BlockFactory>>,
    tool_call_alone: Option<Arc<dyn BlockFactory>>,
    tool_result_alone: Option<Arc<dyn BlockFactory>>,
    custom_default: Option<Arc<dyn BlockFactory>>,
    custom: HashMap<String, Arc<dyn BlockFactory>>,
}

impl BlockRenderer {
    /// Registry pre-populated with the bundled widget factories for
    /// every built-in non-custom block kind.
    #[must_use]
    pub fn with_builtins() -> Self {
        let mut custom: HashMap<String, Arc<dyn BlockFactory>> = HashMap::new();
        custom.insert("kage:compaction".into(), Arc::new(BuiltinCompactionFactory));
        Self {
            user: Some(Arc::new(BuiltinUserFactory)),
            assistant: Some(Arc::new(BuiltinAssistantFactory)),
            thinking: Some(Arc::new(BuiltinThinkingFactory)),
            tool_pair: Some(Arc::new(BuiltinToolPairFactory)),
            tool_call_alone: Some(Arc::new(BuiltinToolCallAloneFactory)),
            tool_result_alone: Some(Arc::new(BuiltinToolResultAloneFactory)),
            custom_default: Some(Arc::new(BuiltinCustomFactory)),
            custom,
        }
    }

    /// Override the renderer for a built-in kind. The kind argument
    /// is one of the [`BuiltinKind`] variants; passing
    /// `BuiltinKind::ToolPair` registers a renderer for paired
    /// tool-call + tool-result blocks specifically.
    pub fn set_builtin(&mut self, kind: BuiltinKind, factory: Arc<dyn BlockFactory>) {
        match kind {
            BuiltinKind::User => self.user = Some(factory),
            BuiltinKind::Assistant => self.assistant = Some(factory),
            BuiltinKind::Thinking => self.thinking = Some(factory),
            BuiltinKind::ToolPair => self.tool_pair = Some(factory),
            BuiltinKind::ToolCallAlone => self.tool_call_alone = Some(factory),
            BuiltinKind::ToolResultAlone => self.tool_result_alone = Some(factory),
            BuiltinKind::Custom => self.custom_default = Some(factory),
        }
    }

    /// Register a renderer for a custom block kind (i.e. a
    /// [`Block::Custom`] whose `kind` field equals `name`).
    pub fn set_custom(&mut self, name: impl Into<String>, factory: Arc<dyn BlockFactory>) {
        self.custom.insert(name.into(), factory);
    }

    /// Look up the widget for a single (non-paired) `block`. Tool
    /// calls and tool results that are part of a merged pair must go
    /// through [`Self::pair_widget_for`] instead; this method
    /// renders them in their unpaired (in-flight / orphan-result)
    /// form.
    ///
    /// Custom blocks resolve via the per-kind registry first, falling
    /// back to the default custom factory. Returns `None` only when
    /// no factory at all is registered for the block's kind, which
    /// can happen for an empty registry created via
    /// [`BlockRenderer::default`] rather than [`Self::with_builtins`].
    #[must_use]
    pub fn widget_for(&self, block: &Block) -> Option<Box<dyn BlockWidget>> {
        match block {
            Block::User { .. } => self.user.as_ref()?.make(block),
            Block::Assistant { .. } => self.assistant.as_ref()?.make(block),
            Block::Thinking { .. } => self.thinking.as_ref()?.make(block),
            Block::ToolCall { .. } => self.tool_call_alone.as_ref()?.make(block),
            Block::ToolResult { .. } => self.tool_result_alone.as_ref()?.make(block),
            Block::Custom { kind, .. } => match self.custom.get(kind) {
                Some(f) => f.make(block),
                None => self.custom_default.as_ref()?.make(block),
            },
            Block::Turn { .. } => builtin_widget_for(block),
        }
    }

    /// Look up the widget for a paired call+result. Used by callers
    /// that have already matched the pair; returns `None` if the
    /// blocks are not the right variants or no tool-pair factory is
    /// registered.
    #[must_use]
    pub fn pair_widget_for(&self, call: &Block, result: &Block) -> Option<Box<dyn BlockWidget>> {
        let factory = self.tool_pair.as_ref()?;
        factory.make_pair(call, result)
    }
}

/// Process-wide block-renderer registry.
///
/// `render_buffer` reads this once per frame instead of rebuilding
/// the builtin set every time, so plugin-supplied custom renderers
/// (see [`register_custom`])
/// persist across frames. Mirrors the `theme` module's global: a
/// single shared value the renderer reads and the host mutates.
static GLOBAL: LazyLock<RwLock<BlockRenderer>> =
    LazyLock::new(|| RwLock::new(BlockRenderer::with_builtins()));

/// The process-wide registry. The renderer takes a read lock for the
/// duration of a frame; the host takes a write lock to register or
/// reset plugin renderers.
#[must_use]
pub fn global() -> &'static RwLock<BlockRenderer> {
    &GLOBAL
}

/// Register (or replace) a plugin renderer for a custom block kind in
/// the global registry. Called by the host for each kind a plugin draws.
pub fn register_custom(name: impl Into<String>, factory: Arc<dyn BlockFactory>) {
    write(global()).set_custom(name, factory);
}

/// Override a built-in block kind's renderer in the global registry.
pub fn register_builtin(kind: BuiltinKind, factory: Arc<dyn BlockFactory>) {
    write(global()).set_builtin(kind, factory);
}

/// Map a reserved builtin-kind name to a [`BuiltinKind`]. `None` for
/// any other string, which the host then treats as a custom kind.
///
/// `tool_pair` is intentionally absent: a merged call+result spans
/// two blocks and needs a different (two-block) renderer shape, so
/// it is not overridable through this single-block path.
#[must_use]
pub fn builtin_kind_from_name(name: &str) -> Option<BuiltinKind> {
    match name {
        "user" => Some(BuiltinKind::User),
        "assistant" => Some(BuiltinKind::Assistant),
        "thinking" => Some(BuiltinKind::Thinking),
        "tool_call" => Some(BuiltinKind::ToolCallAlone),
        "tool_result" => Some(BuiltinKind::ToolResultAlone),
        "custom" => Some(BuiltinKind::Custom),
        _ => None,
    }
}

/// The built-in widget for a non-custom `block`, ignoring any plugin
/// override. `None` for [`Block::Custom`]. A plugin override paints
/// this while its own output is still pending.
pub(crate) fn builtin_widget_for(block: &Block) -> Option<Box<dyn BlockWidget>> {
    match block {
        Block::User { .. } => BuiltinUserFactory.make(block),
        Block::Assistant { .. } => BuiltinAssistantFactory.make(block),
        Block::Thinking { .. } => BuiltinThinkingFactory.make(block),
        Block::ToolCall { .. } => BuiltinToolCallAloneFactory.make(block),
        Block::ToolResult { .. } => BuiltinToolResultAloneFactory.make(block),
        Block::Turn { .. } => super::turn::TurnWidget::from_block(block)
            .map(|widget| Box::new(widget) as Box<dyn BlockWidget>),
        Block::Custom { .. } => None,
    }
}

/// Drop every plugin-registered custom renderer, restoring the
/// builtin defaults. Called on plugin hot-reload so a removed
/// renderer stops taking effect.
pub fn reset_to_builtins() {
    *write(global()) = BlockRenderer::with_builtins();
}

/// Identifier for the built-in kinds that have a default factory.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum BuiltinKind {
    /// [`Block::User`].
    User,
    /// [`Block::Assistant`].
    Assistant,
    /// [`Block::Thinking`].
    Thinking,
    /// Paired [`Block::ToolCall`] + [`Block::ToolResult`].
    ToolPair,
    /// Unpaired in-flight [`Block::ToolCall`] (running, no result yet).
    ToolCallAlone,
    /// Orphan [`Block::ToolResult`] without a matching call.
    ToolResultAlone,
    /// Default fallback for [`Block::Custom`] when no per-kind
    /// override is registered.
    Custom,
}

/// Built-in factory for [`Block::User`].
#[derive(Clone, Copy, Debug, Default)]
pub struct BuiltinUserFactory;

impl BlockFactory for BuiltinUserFactory {
    fn make(&self, block: &Block) -> Option<Box<dyn BlockWidget>> {
        if let Block::User { text } = block {
            Some(Box::new(UserBlockWidget::new(text.clone())))
        } else {
            None
        }
    }
}

/// Built-in factory for [`Block::Assistant`].
#[derive(Clone, Copy, Debug, Default)]
pub struct BuiltinAssistantFactory;

impl BlockFactory for BuiltinAssistantFactory {
    fn make(&self, block: &Block) -> Option<Box<dyn BlockWidget>> {
        if let Block::Assistant { text, live } = block {
            Some(Box::new(AssistantBlockWidget::new(text.clone(), *live)))
        } else {
            None
        }
    }
}

/// Built-in factory for [`Block::Thinking`].
#[derive(Clone, Copy, Debug, Default)]
pub struct BuiltinThinkingFactory;

impl BlockFactory for BuiltinThinkingFactory {
    fn make(&self, block: &Block) -> Option<Box<dyn BlockWidget>> {
        ThinkingBlockWidget::from_block(block).map(|w| Box::new(w) as Box<dyn BlockWidget>)
    }
}

/// Built-in factory for paired tool-call + tool-result blocks.
///
/// Single-block lookups via [`BlockFactory::make`] are not
/// meaningful for this kind (tool pairs span two blocks); the
/// caller uses [`BlockRenderer::pair_widget_for`] which threads
/// both blocks through.
#[derive(Clone, Copy, Debug, Default)]
pub struct BuiltinToolPairFactory;

impl BlockFactory for BuiltinToolPairFactory {
    fn make(&self, _block: &Block) -> Option<Box<dyn BlockWidget>> {
        None
    }

    fn make_pair(&self, call: &Block, result: &Block) -> Option<Box<dyn BlockWidget>> {
        ToolPairBlockWidget::from_pair(call, result).map(|w| Box::new(w) as Box<dyn BlockWidget>)
    }
}

/// Built-in factory for an unpaired in-flight [`Block::ToolCall`].
#[derive(Clone, Copy, Debug, Default)]
pub struct BuiltinToolCallAloneFactory;

impl BlockFactory for BuiltinToolCallAloneFactory {
    fn make(&self, block: &Block) -> Option<Box<dyn BlockWidget>> {
        ToolCallAloneBlockWidget::from_block(block).map(|w| Box::new(w) as Box<dyn BlockWidget>)
    }
}

/// Built-in factory for an orphan [`Block::ToolResult`].
#[derive(Clone, Copy, Debug, Default)]
pub struct BuiltinToolResultAloneFactory;

impl BlockFactory for BuiltinToolResultAloneFactory {
    fn make(&self, block: &Block) -> Option<Box<dyn BlockWidget>> {
        ToolResultAloneBlockWidget::from_block(block).map(|w| Box::new(w) as Box<dyn BlockWidget>)
    }
}

/// Built-in fallback factory for [`Block::Custom`] when no per-kind
/// override is registered. Renders the default header+body card.
#[derive(Clone, Copy, Debug, Default)]
pub struct BuiltinCustomFactory;

impl BlockFactory for BuiltinCustomFactory {
    fn make(&self, block: &Block) -> Option<Box<dyn BlockWidget>> {
        CustomBlockWidget::from_block(block).map(|w| Box::new(w) as Box<dyn BlockWidget>)
    }
}

/// Built-in factory for `Block::Custom { kind: "kage:compaction", .. }`.
/// Produces a [`CompactionBlockWidget`] with a styled summary card so
/// compaction events stand out from regular custom blocks.
#[derive(Clone, Copy, Debug, Default)]
pub struct BuiltinCompactionFactory;

impl BlockFactory for BuiltinCompactionFactory {
    fn make(&self, block: &Block) -> Option<Box<dyn BlockWidget>> {
        CompactionBlockWidget::from_block(block).map(|w| Box::new(w) as Box<dyn BlockWidget>)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Emphasis, widget::RenderCtx};
    use super::*;
    use crate::theme::Theme;

    fn lines_ctx(theme: &Theme) -> RenderCtx<'_> {
        RenderCtx {
            theme,
            focused: false,
            emphasis: Emphasis::None,
            selection: None,
            search_pattern: None,
            cards: crate::view::widget::CardSize::Full,
        }
    }

    fn user_block() -> Block {
        Block::User {
            text: "hello".into(),
        }
    }

    fn custom_block(kind: &str) -> Block {
        Block::Custom {
            kind: kind.into(),
            text: "payload".into(),
            folded: false,
        }
    }

    #[test]
    fn default_registry_is_empty_and_returns_none() {
        let r = BlockRenderer::default();
        assert!(r.widget_for(&user_block()).is_none());
    }

    #[test]
    fn builtins_registry_dispatches_user_blocks() {
        let r = BlockRenderer::with_builtins();
        assert!(r.widget_for(&user_block()).is_some());
    }

    #[test]
    fn usage_is_a_custom_kind_plugins_can_override() {
        // `None` routes `kage:usage` through the per-kind custom map
        // (`set_custom`), which is exactly what
        // `register_builtin` writes.
        assert_eq!(builtin_kind_from_name("kage:usage"), None);
    }

    #[test]
    fn builtins_registry_dispatches_assistant_blocks() {
        let r = BlockRenderer::with_builtins();
        let block = Block::Assistant {
            text: "hi".into(),
            live: false,
        };
        assert!(r.widget_for(&block).is_some());
    }

    #[test]
    fn builtins_registry_dispatches_thinking_blocks() {
        let r = BlockRenderer::with_builtins();
        let mut buf = crate::buffer::Buffer::new();
        buf.push_thinking("thoughts", None);
        assert!(r.widget_for(&buf.blocks()[0]).is_some());
    }

    #[test]
    fn builtins_registry_dispatches_tool_call_alone() {
        let r = BlockRenderer::with_builtins();
        let mut buf = crate::buffer::Buffer::new();
        buf.push_tool_call("c1", "read", serde_json::json!({"path": "x"}));
        assert!(r.widget_for(&buf.blocks()[0]).is_some());
    }

    #[test]
    fn builtins_registry_dispatches_tool_result_alone() {
        let r = BlockRenderer::with_builtins();
        let block = Block::ToolResult {
            call_id: "missing".into(),
            name: "read".into(),
            output: "x".into(),
            is_error: false,
            folded: false,
            duration_ms: Some(1),
        };
        assert!(r.widget_for(&block).is_some());
    }

    #[test]
    fn pair_widget_returns_widget_for_paired_blocks() {
        let r = BlockRenderer::with_builtins();
        let mut buf = crate::buffer::Buffer::new();
        buf.push_tool_call("c1", "read", serde_json::json!({"path": "x"}));
        buf.push_tool_result("c1", "x", false);
        assert!(
            r.pair_widget_for(&buf.blocks()[0], &buf.blocks()[1])
                .is_some()
        );
    }

    #[test]
    fn unknown_custom_kind_falls_back_to_default_factory() {
        let r = BlockRenderer::with_builtins();
        assert!(
            r.widget_for(&custom_block("bogus")).is_some(),
            "default custom factory should render any kind"
        );
    }

    #[test]
    fn empty_registry_with_no_default_returns_none_for_custom() {
        let r = BlockRenderer::default();
        assert!(r.widget_for(&custom_block("bogus")).is_none());
    }

    #[test]
    fn registered_custom_kind_overrides_default_factory() {
        struct CustomFactory;
        impl BlockFactory for CustomFactory {
            fn make(&self, _: &Block) -> Option<Box<dyn BlockWidget>> {
                Some(Box::new(super::super::widget::EmptyBlockWidget))
            }
        }

        let mut r = BlockRenderer::with_builtins();
        r.set_custom("kage:notify", Arc::new(CustomFactory));
        let theme = Theme::default();
        // Registered kind hits the override.
        let registered = r
            .widget_for(&custom_block("kage:notify"))
            .expect("override matches");
        assert!(
            registered.lines(40, &lines_ctx(&theme)).is_empty(),
            "override returns EmptyBlockWidget"
        );
        // Unregistered kind falls back to the default custom
        // factory (CustomBlockWidget), which emits content lines.
        let fallback = r
            .widget_for(&custom_block("other"))
            .expect("default factory matches");
        assert!(!fallback.lines(40, &lines_ctx(&theme)).is_empty());
    }

    #[test]
    fn set_builtin_overrides_factory() {
        struct OverrideFactory;
        impl BlockFactory for OverrideFactory {
            fn make(&self, _: &Block) -> Option<Box<dyn BlockWidget>> {
                Some(Box::new(super::super::widget::EmptyBlockWidget))
            }
        }

        let mut r = BlockRenderer::with_builtins();
        r.set_builtin(BuiltinKind::User, Arc::new(OverrideFactory));
        let theme = Theme::default();
        let widget = r.widget_for(&user_block()).expect("override should match");
        assert!(
            widget.lines(40, &lines_ctx(&theme)).is_empty(),
            "EmptyBlockWidget reports zero rows"
        );
    }

    #[test]
    fn a_registered_tool_pair_factory_takes_effect() {
        struct PairFactory;
        impl BlockFactory for PairFactory {
            fn make(&self, _: &Block) -> Option<Box<dyn BlockWidget>> {
                None
            }

            fn make_pair(&self, _: &Block, _: &Block) -> Option<Box<dyn BlockWidget>> {
                Some(Box::new(super::super::widget::EmptyBlockWidget))
            }
        }

        let mut r = BlockRenderer::with_builtins();
        r.set_builtin(BuiltinKind::ToolPair, Arc::new(PairFactory));
        let mut buf = crate::buffer::Buffer::new();
        buf.push_tool_call("c1", "read", serde_json::json!({"path": "x"}));
        buf.push_tool_result("c1", "x", false);
        let widget = r
            .pair_widget_for(&buf.blocks()[0], &buf.blocks()[1])
            .expect("override should match");
        assert!(widget.lines(40, &lines_ctx(&Theme::default())).is_empty());
    }

    #[test]
    fn factory_trait_is_send_and_sync_for_arc_storage() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Arc<dyn BlockFactory>>();
    }

    #[test]
    fn builtin_kind_names_map_and_tool_pair_is_excluded() {
        assert_eq!(builtin_kind_from_name("user"), Some(BuiltinKind::User));
        assert_eq!(
            builtin_kind_from_name("assistant"),
            Some(BuiltinKind::Assistant)
        );
        assert_eq!(builtin_kind_from_name("custom"), Some(BuiltinKind::Custom));
        assert_eq!(builtin_kind_from_name("tool_pair"), None);
        assert_eq!(builtin_kind_from_name("myplugin:card"), None);
    }

    #[test]
    fn global_registry_starts_with_builtins() {
        let g = global().read().expect("poisoned");
        assert!(g.widget_for(&user_block()).is_some());
    }

    #[test]
    fn register_custom_then_reset_round_trips_on_global() {
        struct Marker;
        impl BlockFactory for Marker {
            fn make(&self, _: &Block) -> Option<Box<dyn BlockWidget>> {
                Some(Box::new(super::super::widget::EmptyBlockWidget))
            }
        }
        register_custom("pt7:test-kind", Arc::new(Marker));
        let theme = Theme::default();
        {
            let g = global().read().expect("poisoned");
            let w = g
                .widget_for(&custom_block("pt7:test-kind"))
                .expect("custom registered");
            assert!(
                w.lines(40, &lines_ctx(&theme)).is_empty(),
                "Marker -> EmptyBlockWidget"
            );
        }
        reset_to_builtins();
        let g = global().read().expect("poisoned");
        // After reset the kind falls back to the default custom
        // factory, which emits content lines.
        assert!(
            !g.widget_for(&custom_block("pt7:test-kind"))
                .expect("default custom factory")
                .lines(40, &lines_ctx(&theme))
                .is_empty()
        );
    }
}

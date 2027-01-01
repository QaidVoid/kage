//! Bridge a Stav projection into the [`BlockWidget`] registry.
//!
//! A [`ProjectionBlockFactory`] holds one checked projection and
//! produces a [`ProjectionBlockWidget`] for every `Block` of the
//! projected kind. The widget reads the retained frame the host's
//! projection worker computed (the host never evaluates a package
//! during paint), picks the variant that fits the current width and
//! fold state, and paints it through [`DisplayBlockWidget`] so a
//! projected block keeps the uniform conversation chrome.
//!
//! Cache misses converge: while the payload is not computed yet the
//! widget paints the built-in widget (a dim `...` for a custom kind),
//! and the next paint after the worker's frame lands re-renders it (the
//! worker raises a repaid flag the live host wiring will read).
//! A declined frame paints the built-in body. A failed frame paints
//! the built-in body plus one visible marker line naming the package,
//! so a broken projection is obvious, never silent.

use std::sync::Arc;

use kage_core::display::{Details, Display, Facts};
use kage_plugin::projections::{ProjectionFrame, StavProjection, pick_variant};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;

use super::display::DisplayBlockWidget;
use super::marked_rows;
use super::registry::{BlockFactory, builtin_widget_for};
use super::widget::{BlockWidget, RenderCtx};
use crate::buffer::Block;

/// A [`BlockFactory`] backed by one Stav projection. Registered into
/// the global registry under the projection's kind, replacing the
/// built-in factory for a built-in kind or the custom slot otherwise.
pub struct ProjectionBlockFactory {
    projection: Arc<StavProjection>,
}

impl ProjectionBlockFactory {
    /// Wrap a checked projection so the registry can dispatch its kind.
    #[must_use]
    pub fn new(projection: Arc<StavProjection>) -> Self {
        Self { projection }
    }
}

impl BlockFactory for ProjectionBlockFactory {
    fn make(&self, block: &Block) -> Option<Box<dyn BlockWidget>> {
        Some(Box::new(ProjectionBlockWidget {
            projection: Arc::clone(&self.projection),
            payload: block_payload(block),
            display: block.display(),
            fallback: builtin_widget_for(block),
        }))
    }
}

/// One block painted from a Stav projection's retained frame.
struct ProjectionBlockWidget {
    projection: Arc<StavProjection>,
    payload: serde_json::Value,
    display: Display,
    fallback: Option<Box<dyn BlockWidget>>,
}

impl ProjectionBlockWidget {
    /// The lines of the built-in body, or the block's canonical text
    /// when no built-in widget exists (a custom kind).
    fn builtin_lines(&self, width: u16, ctx: &RenderCtx<'_>) -> Vec<Line<'static>> {
        if let Some(fallback) = &self.fallback {
            return fallback.lines(width, ctx);
        }
        DisplayBlockWidget::new(Display {
            text: self.display.text.clone(),
            details: None,
        })
        .lines(width, ctx)
    }

    /// The dim placeholder a custom kind paints while its frame is
    /// still pending.
    fn pending_lines(&self, width: u16, ctx: &RenderCtx<'_>) -> Vec<Line<'static>> {
        if let Some(fallback) = &self.fallback {
            return fallback.lines(width, ctx);
        }
        let pending = Line::styled("...", Style::default().add_modifier(Modifier::DIM));
        marked_rows(None, vec![pending], width, ctx.emphasis)
    }
}

impl BlockWidget for ProjectionBlockWidget {
    /// Paint the retained frame: the variant that fits this frame's
    /// width and fold state, or the built-in body while nothing is
    /// retained yet. The package is never called here; a miss converges
    /// when the next paint re-renders after the worker's result lands.
    fn lines(&self, width: u16, ctx: &RenderCtx<'_>) -> Vec<Line<'static>> {
        let mut payload = self.payload.clone();
        if self.projection.exact_width()
            && let Some(object) = payload.as_object_mut()
        {
            object.insert("width".into(), serde_json::json!(width));
        }
        let folded = payload
            .get("folded")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if !self.projection.permitted() {
            // A revoked projection paints the built-in body for good,
            // not the pending placeholder: nothing will converge.
            return self.builtin_lines(width, ctx);
        }
        let body = match self.projection.render(&payload) {
            None => return self.pending_lines(width, ctx),
            Some(ProjectionFrame::Removed) => return self.builtin_lines(width, ctx),
            Some(ProjectionFrame::Failed) => {
                let mut lines = self.builtin_lines(width, ctx);
                let note = format!("[projection `{}` failed]", self.projection.owner());
                let mark = Some(("!", Style::default().fg(ctx.theme.warning_fg)));
                lines.extend(marked_rows(
                    mark,
                    vec![Line::from(note)],
                    width,
                    ctx.emphasis,
                ));
                return lines;
            }
            Some(ProjectionFrame::Body(variants)) => match pick_variant(&variants, width, folded) {
                Some(variant) => Display {
                    text: self.display.text.clone(),
                    details: Some(Details {
                        facts: Facts::default(),
                        body: variant.body.clone(),
                    }),
                },
                None => return self.builtin_lines(width, ctx),
            },
        };
        DisplayBlockWidget::new(body).lines(width, ctx)
    }
}

/// Serialize a block into the JSON payload a projection sees.
/// Always carries `kind`; per-variant fields let a builtin override
/// (e.g. `assistant`) read the same data the built-in widget would.
/// `width` is injected per-frame by the widget, not here.
fn block_payload(block: &Block) -> serde_json::Value {
    match block {
        Block::User { text } => serde_json::json!({ "kind": "user", "text": text }),
        Block::Assistant { text, live } => {
            serde_json::json!({ "kind": "assistant", "text": text, "live": live })
        }
        Block::Thinking {
            text, folded, live, ..
        } => serde_json::json!({
            "kind": "thinking", "text": text, "folded": folded, "live": live,
        }),
        Block::ToolCall {
            call_id,
            name,
            input_summary,
            input_pretty,
            folded,
            phase,
            progress,
            ..
        } => serde_json::json!({
            "kind": "tool_call", "call_id": call_id, "name": name,
            "input_summary": input_summary, "input_pretty": input_pretty,
            "folded": folded, "phase": phase_name(*phase), "progress": progress,
        }),
        Block::ToolResult {
            name,
            output,
            is_error,
            folded,
            duration_ms,
            ..
        } => serde_json::json!({
            "kind": "tool_result", "name": name, "output": output,
            "is_error": is_error, "folded": folded, "duration_ms": duration_ms,
        }),
        Block::Custom { kind, text, folded } => serde_json::json!({
            "kind": kind, "text": text, "folded": folded,
        }),
        Block::Turn { text, fields, .. } => serde_json::json!({
            "kind": "turn", "text": super::turn::closing_text(text, fields),
        }),
    }
}

fn phase_name(phase: super::tool_view::ToolPhase) -> &'static str {
    match phase {
        super::tool_view::ToolPhase::Streaming => "streaming",
        super::tool_view::ToolPhase::Queued => "queued",
        super::tool_view::ToolPhase::Waiting => "waiting",
        super::tool_view::ToolPhase::Approved => "approved",
        super::tool_view::ToolPhase::Running => "running",
        super::tool_view::ToolPhase::Done => "done",
        super::tool_view::ToolPhase::Failed => "failed",
        super::tool_view::ToolPhase::Denied => "denied",
        super::tool_view::ToolPhase::Interrupted => "interrupted",
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use kage_plugin::projections::{ProjectionGrants, ProjectionRegistry, snapshot_renderers};
    use kage_plugin::typed_input::api::Capability;
    use kage_plugin::typed_input::extension::{ConsentV1, Prepared, inspect};

    use super::super::Emphasis;
    use super::*;
    use crate::theme::Theme;

    fn ctx(theme: &Theme) -> RenderCtx<'_> {
        RenderCtx {
            theme,
            focused: false,
            emphasis: Emphasis::None,
            selection: None,
            search_pattern: None,
            cards: crate::view::widget::CardSize::Full,
        }
    }

    fn flatten(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.content.clone()))
            .collect::<Vec<_>>()
            .join("\\n")
    }

    /// The module of the widget-test package: the payload struct, the
    /// decode, and one variant whose body answers the exact width.
    const MODULE: &str = "struct Card { kind: Str, text: Str, folded: Bool, width: Int }\n\
         fn project(payload: Str) -> Str =\n\
         let decoded: Result<Card, Str> = parseJson(payload),\n\
         card: Card = match decoded { ok(value) => value, err(..) => fail(\"no card\") },\n\
         projected: Data = { version = 1, variants = [{ min_width = 0, folded = false, body = { kind = \"key_value\", entries = [{ key = \"w\", value = toStr(card.width) }] } }] }\n\
         in toJson(projected)\n";

    /// A checked projection package of kind `card` whose handler needs
    /// the payload width, with the grants handle the host would hold.
    fn projected(broken: bool) -> (Arc<StavProjection>, ProjectionGrants, &'static str) {
        let owner = "widget-proj";
        let module = if broken {
            MODULE.replace("version = 1", "version = 2")
        } else {
            MODULE.to_owned()
        };
        let files = [
            (
                "kage.plugin.stav",
                "descriptor_version = 1\napi = 1\ncapabilities = [context]\nprojections = { card = { exact_width = true } }\n".to_owned(),
            ),
            (
                "init.stav",
                "import \"./modules/review.stav\" as review\nprojection card { run = review.project }\n".to_owned(),
            ),
            ("modules/review.stav", module),
            (
                "stav.pkg.stav",
                format!("name = \"{owner}\"\nversion = \"0.1.0\"\n"),
            ),
        ];
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(owner);
        fs::create_dir_all(root.join("modules")).unwrap();
        for (path, body) in &files {
            fs::write(root.join(path), body).unwrap();
        }
        let (descriptor, revision) = inspect(&root, owner).unwrap();
        let grants: Vec<Capability> = descriptor.requests.iter().cloned().collect();
        let consent = ConsentV1 {
            root: &root,
            owner,
            revision,
            grants: &grants,
        };
        let package = Arc::new(Prepared::new(&consent, &[]).unwrap());
        let mut registry = ProjectionRegistry::default();
        registry
            .merge_layer(&package.registration().projections, 1)
            .unwrap();
        let live = ProjectionGrants::all(&[owner]);
        let mut projections = snapshot_renderers(&registry, &[package], &live).unwrap();
        assert_eq!(projections.len(), 1);
        (projections.remove(0), live, owner)
    }

    fn card(text: &str) -> Block {
        Block::Custom {
            kind: "card".to_owned(),
            text: text.to_owned(),
            folded: false,
        }
    }

    /// The built-in lines a `card` paints with no projection effect.
    fn builtin_only(text: &str, width: u16, theme: &Theme) -> String {
        let display = Display {
            text: text.to_owned(),
            details: None,
        };
        flatten(&super::super::display::DisplayBlockWidget::new(display).lines(width, &ctx(theme)))
    }

    #[test]
    fn paint_picks_the_variant_that_fits_and_recomputes_per_width() {
        let (projection, _, owner) = projected(false);
        let factory = ProjectionBlockFactory::new(projection);
        let theme = Theme::default();
        for width in [79, 80, 81] {
            let painted = flatten(
                &factory
                    .make(&card("body"))
                    .unwrap()
                    .lines(width, &ctx(&theme)),
            );
            assert!(painted.contains(&format!("{width}")), "{painted}");
            assert!(!painted.contains(owner), "{painted}");
        }
    }

    #[test]
    fn a_revoked_grant_holds_the_builtin_then_paint_converges() {
        let (projection, grants, owner) = projected(false);
        let factory = ProjectionBlockFactory::new(projection);
        let theme = Theme::default();
        let first = flatten(&factory.make(&card("body")).unwrap().lines(79, &ctx(&theme)));
        assert!(first.contains("79"), "{first}");
        grants.set_granted(owner, false);
        for width in [79, 80] {
            let painted = flatten(
                &factory
                    .make(&card("plain"))
                    .unwrap()
                    .lines(width, &ctx(&theme)),
            );
            assert_eq!(painted, builtin_only("plain", width, &theme), "{painted}");
        }
        grants.set_granted(owner, true);
        let painted = flatten(
            &factory
                .make(&card("plain"))
                .unwrap()
                .lines(80, &ctx(&theme)),
        );
        assert!(painted.contains("80"), "{painted}");
    }

    #[test]
    fn a_failed_projection_paints_the_builtin_and_names_the_package() {
        let (projection, _, owner) = projected(true);
        let factory = ProjectionBlockFactory::new(Arc::clone(&projection));
        let theme = Theme::default();
        let painted = flatten(
            &factory
                .make(&card("plain"))
                .unwrap()
                .lines(80, &ctx(&theme)),
        );
        assert!(painted.contains("plain"), "{painted}");
        assert!(
            painted.contains(&format!("[projection `{owner}` failed]")),
            "{painted}"
        );
        assert_eq!(projection.evaluation_count(), 1, "the failure is retained");
        let again = flatten(
            &factory
                .make(&card("plain"))
                .unwrap()
                .lines(80, &ctx(&theme)),
        );
        assert!(
            again.contains(&format!("[projection `{owner}` failed]")),
            "{again}"
        );
        assert_eq!(projection.evaluation_count(), 1);
    }
}

//! Tests for the TUI host glue.

use std::path::PathBuf;

use chrono::Utc;
use kage_session::{EntryId, FORMAT_VERSION, Header, SessionId};

use kage_core::{Message, Role};

use super::*;

#[test]
fn render_session_markdown_covers_roles_and_blocks() {
    let header = Header {
        version: FORMAT_VERSION,
        session: SessionId::new(),
        id: EntryId::new(),
        ts: Utc::now(),
        cwd: PathBuf::from("/work"),
        model: "anthropic:claude".into(),
        backend: None,
        system_prompt: "sp".into(),
        parent_session: None,
        parent_entry: None,
    };
    let history = vec![
        Message::new(
            Role::User,
            vec![Content::Text {
                text: "hi there".into(),
            }],
            None,
        ),
        Message::new(
            Role::Assistant,
            vec![
                Content::Thinking {
                    text: "consider\noptions".into(),
                    signature: None,
                    duration_ms: None,
                },
                Content::Text {
                    text: "answer".into(),
                },
                Content::ToolCall {
                    id: kage_core::ToolCallId::new("c1"),
                    name: "read".into(),
                    input: serde_json::json!({"path": "x"}),
                },
            ],
            None,
        ),
        Message::new(
            Role::ToolResult,
            vec![Content::ToolResultBlock {
                call_id: kage_core::ToolCallId::new("c1"),
                output: "file body".into(),
                is_error: false,
            }],
            None,
        ),
    ];
    let timeline = history
        .iter()
        .map(|m| kage_core::protocol::TimelineItem::Message(std::sync::Arc::new(m.clone())))
        .collect();
    let replay = kage_session::ReplayResult {
        header,
        history: history.into_iter().map(std::sync::Arc::new).collect(),
        compacted_agents: Vec::new(),
        model: "anthropic:claude".into(),
        tool_durations: std::collections::HashMap::new(),
        usage_total: kage_session::ReplayUsage::default(),
        accounting: kage_session::ReplayAccounting::default(),
        times: kage_session::ReplayTimes::default(),
        thinking_level: None,
        title: None,
        swarm_mode: None,
        plan_mode: None,
        timeline,
    };
    let md = render_session_markdown(&replay);
    assert!(md.starts_with("# kage session "));
    assert!(md.contains("## User"));
    assert!(md.contains("## Assistant"));
    assert!(md.contains("## Tool"));
    assert!(md.contains("**thinking**"));
    assert!(md.contains("> consider"));
    assert!(md.contains("**tool call: `read`**"));
    assert!(md.contains("```json"));
    assert!(md.contains("file body"));
}

fn summary(title: Option<&str>, prompt: Option<&str>) -> SessionSummary {
    SessionSummary {
        id: SessionId::new(),
        path: PathBuf::from("/s/a.jsonl"),
        created_at: Utc::now(),
        updated_at: Utc::now(),
        cwd: PathBuf::from("/work"),
        model: "anthropic:claude".into(),
        parent_session: None,
        last_user_prompt: None,
        first_user_prompt: prompt.map(str::to_owned),
        title: title.map(str::to_owned),
        agent: None,
        external_agent: None,
    }
}

#[test]
fn relative_day_labels_today_yesterday_then_date() {
    let now = Utc::now();
    assert_eq!(relative_day(now), "Today");
    assert_eq!(relative_day(now - chrono::Duration::days(1)), "Yesterday");
    let old = now - chrono::Duration::days(9);
    assert_eq!(
        relative_day(old),
        old.with_timezone(&chrono::Local)
            .date_naive()
            .format("%Y-%m-%d")
            .to_string()
    );
}

#[test]
fn label_prefers_title_then_first_prompt_then_placeholder() {
    let with_title = format_session_label(&summary(
        Some("Refactor auth"),
        Some("please refactor auth now"),
    ));
    assert!(with_title.contains("Refactor auth"), "{with_title}");
    assert!(!with_title.contains("please refactor"), "{with_title}");

    let prompt_only = format_session_label(&summary(None, Some("just the prompt")));
    assert!(prompt_only.contains("just the prompt"), "{prompt_only}");

    let neither = format_session_label(&summary(None, None));
    assert_eq!(
        neither, "(untitled session)",
        "label is just the title; date is the section header and \
             time is the picker's right column, neither baked in"
    );
}

#[test]
fn the_label_falls_back_to_the_first_prompt_before_the_last() {
    let mut s = summary(None, Some("where it started"));
    s.last_user_prompt = Some("where it wandered".to_owned());
    let label = format_session_label(&s);
    assert!(label.contains("where it started"), "{label}");
    assert!(!label.contains("wandered"), "{label}");
}

#[test]
fn options_set_in_init_lua_seed_the_first_session() {
    let user = tempfile::tempdir().unwrap();
    std::fs::write(
        user.path().join("init.lua"),
        "kage.opt.thinking_level = 'high'\nkage.opt.compaction_threshold = 0.5\n\
         kage.opt.compaction_reserve_tokens = 12000\n\
         kage.opt.max_provider_retries = 7\nkage.opt.agent_max_depth = 2\nkage.opt.agent_max_running = 8\n\
         kage.opt.swarm_max_items = 64\nkage.opt.swarm_timeout_ms = 60000\n\
         kage.opt.agent_model = 'zai:glm-5'\nkage.opt.agent_thinking = 'low'",
    )
    .unwrap();
    let options = kage_plugin::SharedOptions::default();
    let rt = PluginRuntime::builder()
        .user_dir(Some(user.path().to_path_buf()))
        .options(Arc::clone(&options))
        .build()
        .unwrap();
    let report = kage_plugin::load_all(None, &rt).unwrap();
    assert_eq!(report.init, Some(Ok(())));
    let (loop_cfg, thinking) = startup_options(&options);
    let agents = crate::engine::AgentSetup::from_options(
        kage_core::agents::AgentDefs::builtin(),
        &lock(&options),
        crate::engine::Background::Wake,
    );
    assert_eq!(thinking, Some(kage_core::ThinkingLevel::High));
    assert_eq!((agents.max_depth, agents.max_running), (2, 8));
    assert_eq!(
        (agents.swarm_max_items, agents.swarm_timeout_ms),
        (64, 60_000)
    );
    assert_eq!(agents.model.as_deref(), Some("zai/glm-5"));
    assert_eq!(agents.thinking, Some(kage_core::ThinkingLevel::Low));
    assert!((loop_cfg.compaction_threshold - 0.5).abs() < f32::EPSILON);
    assert_eq!(loop_cfg.compaction_reserve_tokens, 12_000);
    assert_eq!(loop_cfg.max_provider_retries, 7);

    let defaults = crate::engine::AgentSetup::from_options(
        kage_core::agents::AgentDefs::builtin(),
        &kage_core::options::OptionStore::default(),
        crate::engine::Background::Wake,
    );
    assert_eq!((defaults.model, defaults.thinking), (None, None));
}

#[test]
fn lua_compaction_reserve_overrides_config_for_the_next_session_only() {
    let mut config = kage_core::config::Config::default();
    config.loop_settings.compaction_reserve_tokens = 24_000;
    let (store, errors) = kage_core::options::OptionStore::from_config(&config);
    assert!(errors.is_empty(), "{errors:?}");
    let options = Arc::new(std::sync::Mutex::new(store));
    let (current, _) = startup_options(&options);
    assert_eq!(current.compaction_reserve_tokens, 24_000);

    let rt = PluginRuntime::builder()
        .options(Arc::clone(&options))
        .build()
        .unwrap();
    rt.eval("kage.opt.compaction_reserve_tokens = 0").unwrap();
    let (next, _) = startup_options(&options);
    assert_eq!(next.compaction_reserve_tokens, 0);
    assert!((next.compaction_threshold - current.compaction_threshold).abs() < f32::EPSILON);
    assert_eq!(current.compaction_reserve_tokens, 24_000);
    assert_eq!(config.loop_settings.compaction_reserve_tokens, 24_000);
}

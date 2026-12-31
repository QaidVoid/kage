//! The session mode helpers the store and the composer share.
//!
//! The mode is one select config option. The store reads it to decide
//! whether plan mode is on, and Shift+Tab in the composer cycles through
//! its values.

use kage_client::Session;
use kage_client::wire::{SessionConfigKind, SessionConfigOption};
use kage_core::permissions::PermissionMode;

/// The select config option `id` of a session, when the agent
/// advertised it as a select.
#[must_use]
pub(crate) fn select_option<'a>(session: &'a Session, id: &str) -> Option<&'a SessionConfigOption> {
    session
        .config_options
        .iter()
        .find(|option| option.id == id && option.kind == SessionConfigKind::Select)
}

/// The mode id that is active now: what `current_mode_update` last
/// marked, else what the mode option reports.
#[must_use]
pub(crate) fn active_mode(session: &Session) -> Option<String> {
    session
        .mode
        .clone()
        .or_else(|| select_option(session, "mode").map(|option| option.current_value.clone()))
}

/// The value of the mode option that is plan mode.
pub(crate) const PLAN_MODE: &str = "plan";

/// The mode Shift+Tab moves to from `current`. The modes of kage follow
/// their own cycle, which offers Bypass Permissions only once `bypass`
/// says it was used. The modes of an external agent follow the order it
/// lists them in. An option without values cycles nowhere.
#[must_use]
pub(crate) fn next_mode_value(
    option: &SessionConfigOption,
    current: &str,
    bypass: bool,
) -> Option<String> {
    let values = &option.options;
    let offered = |id: &str| values.iter().any(|value| value.value == id);
    if let Ok(mode) = PermissionMode::parse(current)
        && PermissionMode::ALL.iter().all(|mode| offered(mode.id()))
    {
        return Some(mode.next(bypass).id().to_owned());
    }
    let index = values
        .iter()
        .position(|value| value.value == current)
        .map_or(0, |index| (index + 1) % values.len());
    values.get(index).map(|value| value.value.clone())
}

#[cfg(test)]
mod tests {
    use kage_client::Session;
    use kage_client::wire::{SessionConfigKind, SessionConfigOption, SessionConfigSelectOption};

    use kage_core::permissions::PermissionMode;

    use super::{active_mode, next_mode_value, select_option};

    fn mode_session(current: &str, marked: Option<&str>, values: &[&str]) -> Session {
        let mut session = Session::new("s1");
        session.config_options = vec![SessionConfigOption {
            id: "mode".into(),
            name: "Mode".into(),
            description: None,
            category: None,
            kind: SessionConfigKind::Select,
            current_value: current.into(),
            options: values
                .iter()
                .map(|value| SessionConfigSelectOption {
                    value: (*value).into(),
                    name: (*value).into(),
                    description: None,
                })
                .collect(),
        }];
        session.mode = marked.map(str::to_owned);
        session
    }

    #[test]
    fn the_cycle_offers_bypass_once_used_and_never_dont_ask() {
        let session = mode_session("ask", None, &PermissionMode::ALL.map(PermissionMode::id));
        let option = select_option(&session, "mode").unwrap();
        let next = |current, bypass| next_mode_value(option, current, bypass).unwrap();
        assert_eq!(next("ask", false), "accept-edits");
        assert_eq!(next("accept-edits", false), "plan");
        assert_eq!(next("plan", false), "ask");
        assert_eq!(next("plan", true), "bypass");
        assert_eq!(next("bypass", true), "ask");
        assert_eq!(next("dont-ask", true), "ask");
    }

    #[test]
    fn an_external_agent_cycles_through_the_modes_it_lists() {
        let session = mode_session("code", Some("ask"), &["ask", "code", "plan"]);
        let option = select_option(&session, "mode").unwrap();
        let next = |current| next_mode_value(option, current, false);
        assert_eq!(next("code").as_deref(), Some("plan"));
        assert_eq!(next("plan").as_deref(), Some("ask"));
        assert_eq!(
            next("mystery").as_deref(),
            Some("ask"),
            "an unknown mode starts the cycle"
        );
        assert_eq!(
            active_mode(&session).as_deref(),
            Some("ask"),
            "the mark wins over the option value"
        );
        let empty = mode_session("ask", None, &[]);
        let option = select_option(&empty, "mode").unwrap();
        assert_eq!(next_mode_value(option, "ask", false), None);
    }
}

//! Rules for websites (`permissions.hosts`).
//!
//! A rule names one host, such as `docs.rs`, or every host below one, such
//! as `*.example.com`. The port and the path of an address do not matter.

use std::collections::BTreeMap;

use url::{Host, Url};

use super::{PermissionAction, strongest};

/// Checks that `rule` names a host.
///
/// # Errors
///
/// A sentence that says what is wrong with the rule.
pub fn check(rule: &str) -> Result<(), String> {
    let name = rule.strip_prefix("*.").unwrap_or(rule);
    if name.contains('*') || Host::parse(name).is_err() {
        return Err(format!(
            "`{rule}` is not the name of a site; write it like `docs.rs`, or `*.example.com` \
             for every site below it"
        ));
    }
    Ok(())
}

/// What `rules` say about fetching `address`. Denying wins over asking,
/// and asking over allowing. `None` when no rule covers its host.
#[must_use]
pub fn verdict(
    rules: &BTreeMap<String, PermissionAction>,
    address: &str,
) -> Option<PermissionAction> {
    if rules.is_empty() {
        return None;
    }
    let host = host_of(address)?;
    strongest(
        rules
            .iter()
            .filter(|(rule, _)| covers(rule, &host))
            .map(|(_, action)| *action),
    )
}

/// The rule for exactly the host of `address`.
#[must_use]
pub fn suggest(address: &str) -> Option<String> {
    host_of(address)
}

fn covers(rule: &str, host: &str) -> bool {
    let named = |name: &str| Host::parse(name).ok().map(|name| plain(&name));
    match rule.strip_prefix("*.") {
        Some(parent) => named(parent).is_some_and(|parent| {
            host.strip_suffix(&parent)
                .is_some_and(|rest| rest.ends_with('.'))
        }),
        None => named(rule).as_deref() == Some(host),
    }
}

/// The host of `address`, which may lack its scheme.
fn host_of(address: &str) -> Option<String> {
    let parsed = Url::parse(address)
        .ok()
        .filter(Url::has_host)
        .or_else(|| Url::parse(&format!("https://{address}")).ok())?;
    parsed.host().map(|host| plain(&host))
}

/// `host` without the dot that may end a full name.
fn plain<S: AsRef<str>>(host: &Host<S>) -> String {
    let host = match host {
        Host::Domain(name) => name.as_ref().to_owned(),
        Host::Ipv4(address) => address.to_string(),
        Host::Ipv6(address) => format!("[{address}]"),
    };
    host.trim_end_matches('.').to_owned()
}

#[cfg(test)]
mod tests {
    use super::PermissionAction::{Allow, Ask, Deny};
    use super::*;

    #[test]
    fn a_rule_covers_its_host_and_nothing_that_only_looks_like_it() {
        let rules = [
            ("docs.rs", Allow),
            ("*.example.com", Ask),
            ("a.example.com", Deny),
        ]
        .map(|(rule, action)| (rule.to_owned(), action))
        .into();
        for (address, expected) in [
            ("https://docs.rs/serde", Some(Allow)),
            ("https://DOCS.rs.:8443/", Some(Allow)),
            ("docs.rs/serde", Some(Allow)),
            ("https://docs.rs.evil.net/", None),
            ("https://docs.rs@evil.net/", None),
            ("https://evil.net\\@docs.rs/", None),
            ("https://notdocs.rs/", None),
            ("https://b.example.com/", Some(Ask)),
            ("https://a.example.com/", Some(Deny)),
            ("https://example.com/", None),
            ("https://badexample.com/", None),
        ] {
            assert_eq!(verdict(&rules, address), expected, "{address}");
        }
    }

    #[test]
    fn a_rule_must_be_a_host() {
        for rule in [
            "docs.rs",
            "*.example.com",
            "127.0.0.1",
            "[::1]",
            "b\u{fc}cher.example",
        ] {
            check(rule).unwrap();
        }
        for rule in [
            "",
            "*",
            "*.",
            "https://docs.rs",
            "docs.rs/serde",
            "docs.rs:80",
            "a.*.com",
        ] {
            assert!(check(rule).is_err(), "{rule}");
        }
    }
}

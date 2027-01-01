//! The themes the client offers, by name.
//!
//! The palettes belong to the desktop shell. This module carries the names
//! the stored theme choice holds and the labels they show as.

use kage_client::wire::UserTheme;

/// The themes that ship with kage, in the order the settings show them.
pub const BUNDLED: [&str; 4] = ["kage-shadow", "kage-dawn", "kimi-dark", "kimi-light"];

/// The names of every theme to choose from: the bundled ones, then those of
/// `user` whose name no bundled theme has.
#[must_use]
pub fn names(user: &[UserTheme]) -> Vec<String> {
    let own = user
        .iter()
        .map(|theme| theme.name.as_str())
        .filter(|name| !BUNDLED.contains(name) && *name != "system");
    BUNDLED.into_iter().chain(own).map(str::to_owned).collect()
}

/// The theme System draws on a dark or a light desktop when the config
/// names `stored` for it: the kage theme for nothing or for a theme that is
/// not in `user` or bundled.
#[must_use]
pub fn system(dark: bool, stored: Option<&str>, user: &[UserTheme]) -> String {
    let known = names(user);
    stored
        .filter(|stored| known.iter().any(|name| name == stored))
        .unwrap_or(default_for(dark))
        .to_owned()
}

/// The kage theme for a dark or a light desktop.
#[must_use]
pub fn default_for(dark: bool) -> &'static str {
    if dark { "kage-shadow" } else { "kage-dawn" }
}

/// The name a theme card shows.
#[must_use]
pub fn label(name: &str) -> String {
    match name {
        "kage-shadow" => "kage shadow",
        "kage-dawn" => "kage dawn",
        "kimi-dark" => "Kimi dark",
        "kimi-light" => "Kimi light",
        other => other,
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::label;

    #[test]
    fn the_bundled_names_have_display_labels() {
        assert_eq!(label("kage-shadow"), "kage shadow");
        assert_eq!(label("kage-dawn"), "kage dawn");
        assert_eq!(label("kimi-dark"), "Kimi dark");
        assert_eq!(label("kimi-light"), "Kimi light");
        assert_eq!(label("mine"), "mine");
    }
}

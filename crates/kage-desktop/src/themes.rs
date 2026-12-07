//! The names the client shows for its bundled themes.
//!
//! The palettes belong to the desktop shell; this module carries the
//! display labels the stored theme choice maps onto.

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

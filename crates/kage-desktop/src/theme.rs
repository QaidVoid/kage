//! The theme choice the client remembers.
//!
//! The palettes themselves belong to the smudge shell (see
//! [`crate::smudge_app::theme`]); this module carries only the stored
//! choice, which preferences serialize and the vim layer sets.

use serde::{Deserialize, Serialize};

/// The theme the user chose: System, which follows the platform's
/// appearance, or one theme by name.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum ThemeChoice {
    /// The config's dark or light pick, following the desktop.
    #[default]
    System,
    /// One bundled or user theme.
    Named(String),
}

impl From<String> for ThemeChoice {
    /// Reads a stored choice, the names older clients stored included.
    fn from(name: String) -> Self {
        match name.as_str() {
            "system" => Self::System,
            "shadow" => Self::Named("kage-shadow".to_owned()),
            "dawn" => Self::Named("kage-dawn".to_owned()),
            _ => Self::Named(name),
        }
    }
}

impl From<ThemeChoice> for String {
    fn from(choice: ThemeChoice) -> Self {
        match choice {
            ThemeChoice::System => "system".to_owned(),
            ThemeChoice::Named(name) => name,
        }
    }
}

impl ThemeChoice {
    /// The label the theme cards show.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::System => "System".to_owned(),
            Self::Named(name) => crate::themes::label(name),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ThemeChoice;

    #[test]
    fn the_stored_choice_reads_its_older_names() {
        assert_eq!(ThemeChoice::from("system".to_owned()), ThemeChoice::System);
        assert_eq!(
            ThemeChoice::from("shadow".to_owned()),
            ThemeChoice::Named("kage-shadow".to_owned())
        );
        assert_eq!(
            String::from(ThemeChoice::Named("kage-dawn".to_owned())),
            "kage-dawn"
        );
    }
}

//! Description of an in-process app attached to a room.

/// Name and purpose of an app, validated at construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSpec {
    name: String,
    purpose: String,
}

/// Why an [`AppSpec`] was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidAppSpec {
    /// The name is empty after trimming.
    #[error("app name is empty")]
    EmptyName,
    /// The name exceeds [`AppSpec::MAX_NAME_CHARS`].
    #[error("app name is too long")]
    NameTooLong,
    /// The purpose is empty after trimming.
    #[error("app purpose is empty")]
    EmptyPurpose,
    /// The purpose exceeds [`AppSpec::MAX_PURPOSE_CHARS`].
    #[error("app purpose is too long")]
    PurposeTooLong,
    /// The name or purpose contains a control character.
    #[error("app name or purpose contains a control character")]
    ControlCharacter,
}

impl AppSpec {
    /// Maximum length of the name, in chars.
    pub const MAX_NAME_CHARS: usize = 64;
    /// Maximum length of the purpose, in chars.
    pub const MAX_PURPOSE_CHARS: usize = 200;

    /// Builds a spec from a name and a purpose, trimming both.
    pub fn new(
        name: impl Into<String>,
        purpose: impl Into<String>,
    ) -> Result<Self, InvalidAppSpec> {
        let name = name.into().trim().to_owned();
        let purpose = purpose.into().trim().to_owned();
        if name.is_empty() {
            return Err(InvalidAppSpec::EmptyName);
        }
        if purpose.is_empty() {
            return Err(InvalidAppSpec::EmptyPurpose);
        }
        if name.chars().any(char::is_control) || purpose.chars().any(char::is_control) {
            return Err(InvalidAppSpec::ControlCharacter);
        }
        if name.chars().count() > Self::MAX_NAME_CHARS {
            return Err(InvalidAppSpec::NameTooLong);
        }
        if purpose.chars().count() > Self::MAX_PURPOSE_CHARS {
            return Err(InvalidAppSpec::PurposeTooLong);
        }
        Ok(Self { name, purpose })
    }

    /// The trimmed name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The trimmed purpose.
    pub fn purpose(&self) -> &str {
        &self.purpose
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_and_accepts() {
        let spec = AppSpec::new("  Recorder ", " Transcript\t").expect("valid");
        assert_eq!(spec.name(), "Recorder");
        assert_eq!(spec.purpose(), "Transcript");
    }

    #[test]
    fn rejects_empty_after_trim() {
        assert_eq!(AppSpec::new("  ", "p"), Err(InvalidAppSpec::EmptyName));
        assert_eq!(AppSpec::new("n", " \n "), Err(InvalidAppSpec::EmptyPurpose));
    }

    #[test]
    fn rejects_too_long() {
        let name = "a".repeat(AppSpec::MAX_NAME_CHARS + 1);
        let purpose = "a".repeat(AppSpec::MAX_PURPOSE_CHARS + 1);
        assert_eq!(AppSpec::new(name, "p"), Err(InvalidAppSpec::NameTooLong));
        assert_eq!(
            AppSpec::new("n", purpose),
            Err(InvalidAppSpec::PurposeTooLong)
        );
        assert!(AppSpec::new("a".repeat(AppSpec::MAX_NAME_CHARS), "p").is_ok());
    }

    #[test]
    fn rejects_control_characters() {
        assert_eq!(
            AppSpec::new("Rec\u{0007}", "p"),
            Err(InvalidAppSpec::ControlCharacter)
        );
        assert_eq!(
            AppSpec::new("n", "a\nb"),
            Err(InvalidAppSpec::ControlCharacter)
        );
    }
}

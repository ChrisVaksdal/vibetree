use std::fmt;

use thiserror::Error;

/// Maximum length of a [`Name`].
pub const MAXIMUM_NAME_LENGTH: usize = 64;

/// A name used for workspaces, repositories, agents and caches.
///
/// Names end up in tmux session names, branch names, file paths and agent
/// ids, so they are restricted to ASCII letters, digits, `-` and `_`, and
/// must start with a letter or digit.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name(String);

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NameError {
    #[error("name is empty")]
    Empty,
    #[error("name is longer than {MAXIMUM_NAME_LENGTH} characters")]
    TooLong,
    #[error("name must start with a letter or digit")]
    InvalidStart,
    #[error("name may only contain letters, digits, '-' and '_' (found {0:?})")]
    InvalidCharacter(char),
}

impl Name {
    pub fn new(value: impl Into<String>) -> Result<Self, NameError> {
        let value = value.into();
        let mut characters = value.chars();
        let Some(first) = characters.next() else {
            return Err(NameError::Empty);
        };
        if value.len() > MAXIMUM_NAME_LENGTH {
            return Err(NameError::TooLong);
        }
        if !first.is_ascii_alphanumeric() {
            return Err(NameError::InvalidStart);
        }
        if let Some(invalid) = characters.find(|character| {
            !(character.is_ascii_alphanumeric() || *character == '-' || *character == '_')
        }) {
            return Err(NameError::InvalidCharacter(invalid));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Name {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for Name {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_names() {
        for value in ["orbit", "orbit-web", "task_42", "42"] {
            assert!(Name::new(value).is_ok(), "{value}");
        }
    }

    #[test]
    fn rejects_invalid_names() {
        assert_eq!(Name::new(""), Err(NameError::Empty));
        assert_eq!(Name::new("-web"), Err(NameError::InvalidStart));
        assert_eq!(
            Name::new("orbit.web"),
            Err(NameError::InvalidCharacter('.'))
        );
        assert_eq!(
            Name::new("orbit:web"),
            Err(NameError::InvalidCharacter(':'))
        );
        assert_eq!(Name::new("a".repeat(65)), Err(NameError::TooLong));
    }
}

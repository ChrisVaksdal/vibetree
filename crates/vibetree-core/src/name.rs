use std::fmt;

use thiserror::Error;

/// Maximum length of a [`Name`].
pub const MAXIMUM_NAME_LENGTH: usize = 64;

/// A name used for vibetrees, vibes, repositories, caches and hosts.
///
/// Names end up in tmux session names, branch names, file paths and vibe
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

impl std::str::FromStr for Name {
    type Err = NameError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}

impl serde::Serialize for Name {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for Name {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

/// Turns arbitrary text (a directory name, a host name) into a [`Name`]:
/// invalid characters become `-`, and the result is trimmed to length.
/// Returns `None` if nothing usable is left.
pub fn sanitize(value: &str) -> Option<Name> {
    let replaced: String = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = replaced.trim_start_matches(['-', '_']);
    let shortened: String = trimmed.chars().take(MAXIMUM_NAME_LENGTH).collect();
    Name::new(shortened.trim_end_matches('-')).ok()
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
    fn sanitizes() {
        assert_eq!(sanitize("devbox.local").unwrap().as_str(), "devbox-local");
        assert_eq!(sanitize(".hidden repo").unwrap().as_str(), "hidden-repo");
        assert_eq!(sanitize("..."), None);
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

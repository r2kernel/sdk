//! The error type of the SDK.
use std::fmt;

/// Why a call failed. Later versions may add kinds.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The other side answered with a refusal. [`Error::refused`](Self::refused)
    /// builds one.
    #[non_exhaustive]
    Refused {
        /// The machine-readable reason, or empty when the other side sent none.
        code: String,
        /// The reason for people.
        message: String,
    },
    /// No answer arrived in time. Whether the request had an effect is unknown.
    Timeout(String),
    /// A resource of this call is still in use, such as a Control lane.
    Busy(String),
    /// The deployment or operator has not connected this requirement.
    NotBound(String),
    /// The call does not match the declared contract.
    Contract(String),
    /// A manifest or deployment file is invalid.
    Manifest(String),
    /// A message could not be encoded or decoded.
    Codec(String),
    /// Configuration data is missing or invalid.
    Config(String),
    /// The runtime library, Control or the operating system failed.
    Runtime(String),
}

/// The result of the calls of this SDK.
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    /// A refusal to return from a handler. The caller receives both texts.
    pub fn refused(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Refused { code: code.into(), message: message.into() }
    }

    /// The reason of a refusal, if this is one and it has a reason.
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Refused { code, .. } if !code.is_empty() => Some(code),
            _ => None,
        }
    }

    /// The text that carries an error to the caller of a handler.
    pub(crate) fn to_wire(&self) -> String {
        match self {
            Self::Refused { code, message } if code.is_empty() => message.clone(),
            Self::Refused { code, message } => format!("{code}: {message}"),
            _ => self.to_string(),
        }
    }

    /// The refusal in the text a provider answered; the opposite of `to_wire`.
    pub(crate) fn from_wire(text: &str) -> Self {
        let is_code = |code: &str| {
            code.starts_with(|first: char| first.is_ascii_lowercase())
                && code.chars().all(|character| matches!(character, 'a'..='z' | '0'..='9' | '_'))
        };
        match text.split_once(": ") {
            Some((code, message)) if is_code(code) => Self::refused(code, message),
            _ => Self::refused("", text),
        }
    }

    /// The error of an internal call. A typed error keeps its kind.
    pub(crate) fn from_internal(error: Box<dyn std::error::Error + Send + Sync>) -> Self {
        let error = match error.downcast::<Self>() {
            Ok(error) => return *error,
            Err(error) => error,
        };
        let error = match error.downcast::<crate::start_limits::NoReply>() {
            Ok(no_reply) => return Self::from_internal(no_reply.0),
            Err(error) => error,
        };
        let message = error.to_string();
        if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
            matches!(error.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock)
        }) {
            return Self::Timeout(message);
        }
        Self::Runtime(message)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused { code, message } if code.is_empty() => write!(formatter, "refused: {message}"),
            Self::Refused { code, message } => write!(formatter, "refused ({code}): {message}"),
            Self::Timeout(message) => write!(formatter, "timeout: {message}"),
            Self::Busy(message) => write!(formatter, "busy: {message}"),
            Self::NotBound(message)
            | Self::Contract(message)
            | Self::Manifest(message)
            | Self::Codec(message)
            | Self::Config(message)
            | Self::Runtime(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for Error {}

impl From<Box<dyn std::error::Error + Send + Sync>> for Error {
    fn from(error: Box<dyn std::error::Error + Send + Sync>) -> Self {
        Self::from_internal(error)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::from_internal(error.into())
    }
}

impl From<crate::library::LibraryError> for Error {
    fn from(error: crate::library::LibraryError) -> Self {
        Self::Runtime(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_errors_keep_their_kind() {
        let refused = Error::refused("stale_session", "read the state again");
        assert_eq!(Error::from_internal(Box::new(refused.clone())), refused);
        assert_eq!(refused.code(), Some("stale_session"));
        assert_eq!(refused.to_string(), "refused (stale_session): read the state again");
        let late = std::io::Error::new(std::io::ErrorKind::TimedOut, "late");
        assert_eq!(Error::from(late), Error::Timeout("late".into()));
        assert_eq!(Error::from_internal("broken".into()), Error::Runtime("broken".into()));
    }

    #[test]
    fn a_refusal_keeps_its_code_on_the_way_to_the_caller() {
        let refused = Error::refused("stale_session", "read: again");
        assert_eq!(Error::from_wire(&refused.to_wire()), refused);
        assert_eq!(Error::from_wire("Servo fault: axis 2"), Error::refused("", "Servo fault: axis 2"));
        assert_eq!(Error::from_wire(&Error::Contract("no such axis".into()).to_wire()), Error::refused("", "no such axis"));
    }
}

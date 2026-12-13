//! The error type of the crate.

use core::fmt;

pub use grokpb::connect::{Code, ConnectError};

/// What exactly was wrong with the bytes the server sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolError {
    /// Status line or header syntax.
    BadHead,
    /// The response head does not fit the receive buffer.
    HeadTooLarge,
    /// `Content-Length` / chunk framing.
    BadFraming,
    /// The body or stream ended early.
    Truncated,
    /// Connect envelope framing or trailer.
    BadEnvelope,
    /// Protobuf wire format.
    BadProto,
    /// JSON syntax, or a required member is missing.
    BadJson,
    /// A compressed body or message although none was advertised.
    UnsupportedEncoding,
    /// A success status with an unexpected `Content-Type`.
    UnexpectedContentType,
}

/// Everything that can go wrong in this crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The connection could not be opened.
    Connect,
    /// The connection failed or was closed in the middle of an exchange.
    Io,
    /// A deadline or an inactivity timeout expired.
    Timeout,
    /// The server sent something that is not valid HTTP, Connect, protobuf or JSON.
    Protocol(ProtocolError),
    /// The server answered an RPC with a Connect error.
    Rpc(ConnectError),
    /// An auth REST call was answered with this unexpected HTTP status.
    Http(u16),
    /// A response, message or field is larger than the configured limit.
    TooLarge,
    /// There is no session: sign in first.
    NotLoggedIn,
    /// The server revoked the session (`shouldLogout`); the stored tokens were wiped.
    SessionRevoked,
    /// The organisation's device policy forbids signing in on this device.
    LoginDenied,
    /// The login was not completed: too many failures or the poll budget ran out.
    LoginFailed,
    /// The persistent store reported a failure.
    Store,
    /// The user removed this computer from the account.
    ComputerRemoved,
    /// The operation was cancelled locally (shutdown, network reset).
    Cancelled,
    /// A configuration value or argument is unusable; the text says which.
    Config(&'static str),
}

impl Error {
    /// The Connect code of an RPC error.
    pub fn code(&self) -> Option<Code> {
        match self {
            Error::Rpc(e) => Some(e.code),
            _ => None,
        }
    }

    /// True for an RPC error with this code.
    pub fn is_code(&self, code: Code) -> bool {
        self.code() == Some(code)
    }

    /// Network-level trouble that a later retry may cure.
    pub fn is_transient(&self) -> bool {
        match self {
            Error::Connect | Error::Io | Error::Timeout | Error::Protocol(_) | Error::Http(_) => {
                true
            }
            Error::Rpc(e) => matches!(
                e.code,
                Code::Unavailable
                    | Code::DeadlineExceeded
                    | Code::Internal
                    | Code::Unknown
                    | Code::ResourceExhausted
                    | Code::Aborted
            ),
            _ => false,
        }
    }

    /// The session is gone and the user must sign in again.
    pub fn needs_login(&self) -> bool {
        matches!(self, Error::NotLoggedIn | Error::SessionRevoked)
    }
}

impl From<ProtocolError> for Error {
    fn from(e: ProtocolError) -> Self {
        Error::Protocol(e)
    }
}

impl From<ConnectError> for Error {
    fn from(e: ConnectError) -> Self {
        Error::Rpc(e)
    }
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ProtocolError::BadHead => "malformed HTTP response head",
            ProtocolError::HeadTooLarge => "HTTP response head exceeds the receive buffer",
            ProtocolError::BadFraming => "malformed HTTP body framing",
            ProtocolError::Truncated => "response ended early",
            ProtocolError::BadEnvelope => "malformed Connect envelope",
            ProtocolError::BadProto => "malformed protobuf message",
            ProtocolError::BadJson => "malformed JSON",
            ProtocolError::UnsupportedEncoding => {
                "compressed response although no compression was advertised"
            }
            ProtocolError::UnexpectedContentType => "unexpected content type",
        })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Connect => f.write_str("cannot connect to the server"),
            Error::Io => f.write_str("connection failed"),
            Error::Timeout => f.write_str("timed out"),
            Error::Protocol(e) => write!(f, "protocol error: {e}"),
            Error::Rpc(e) => write!(f, "server error: {e}"),
            Error::Http(status) => write!(f, "unexpected HTTP status {status}"),
            Error::TooLarge => f.write_str("response exceeds the configured limit"),
            Error::NotLoggedIn => f.write_str("not signed in"),
            Error::SessionRevoked => f.write_str("the session was revoked; sign in again"),
            Error::LoginDenied => f.write_str(
                "sign-in on this device is restricted by your organization's device policy",
            ),
            Error::LoginFailed => f.write_str("the sign-in did not complete"),
            Error::Store => f.write_str("persistent storage failed"),
            Error::ComputerRemoved => f.write_str("this computer was removed from the account"),
            Error::Cancelled => f.write_str("cancelled"),
            Error::Config(what) => write!(f, "configuration: {what}"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for Error {}

/// `Result` with this crate's [`Error`].
pub type Result<T> = core::result::Result<T, Error>;

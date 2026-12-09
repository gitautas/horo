//! A single error type for everything the core's calls can fail with.
//!
//! The SDK's own errors are boxed: unboxed, the largest of them made every
//! `Result` the core returns over 200 bytes.

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not signed in")]
    NotSignedIn,

    #[error("{0}")]
    Auth(String),

    #[error("unknown room {0}")]
    UnknownRoom(String),

    #[error("no open timeline for room {0}")]
    NoTimeline(String),

    #[error("{0}")]
    Matrix(Box<matrix_sdk::Error>),

    #[error("{0}")]
    MatrixHttp(Box<matrix_sdk::HttpError>),

    #[error("{0}")]
    Id(#[from] matrix_sdk::IdParseError),

    #[error("{0}")]
    ClientBuild(Box<matrix_sdk::ClientBuildError>),

    #[error("{0}")]
    Timeline(Box<matrix_sdk_ui::timeline::Error>),

    #[error("{0}")]
    RoomList(Box<matrix_sdk_ui::room_list_service::Error>),

    #[error("{0}")]
    Io(#[from] std::io::Error),

    #[error("{0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Http(Box<reqwest::Error>),

    #[error("{0}")]
    Other(String),
}

impl From<matrix_sdk::Error> for Error {
    fn from(e: matrix_sdk::Error) -> Self {
        Self::Matrix(Box::new(e))
    }
}

impl From<matrix_sdk::HttpError> for Error {
    fn from(e: matrix_sdk::HttpError) -> Self {
        Self::MatrixHttp(Box::new(e))
    }
}

impl From<matrix_sdk::ClientBuildError> for Error {
    fn from(e: matrix_sdk::ClientBuildError) -> Self {
        Self::ClientBuild(Box::new(e))
    }
}

impl From<matrix_sdk_ui::timeline::Error> for Error {
    fn from(e: matrix_sdk_ui::timeline::Error) -> Self {
        Self::Timeline(Box::new(e))
    }
}

impl From<matrix_sdk_ui::room_list_service::Error> for Error {
    fn from(e: matrix_sdk_ui::room_list_service::Error) -> Self {
        Self::RoomList(Box::new(e))
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        Self::Http(Box::new(e))
    }
}

impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        Self::Other(e.to_string())
    }
}

impl From<url::ParseError> for Error {
    fn from(e: url::ParseError) -> Self {
        Self::Other(e.to_string())
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

//! A single error type for everything the core's calls can fail with.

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
    Matrix(#[from] matrix_sdk::Error),

    #[error("{0}")]
    MatrixHttp(#[from] matrix_sdk::HttpError),

    #[error("{0}")]
    Id(#[from] matrix_sdk::IdParseError),

    #[error("{0}")]
    ClientBuild(#[from] matrix_sdk::ClientBuildError),

    #[error("{0}")]
    Timeline(#[from] matrix_sdk_ui::timeline::Error),

    #[error("{0}")]
    RoomList(#[from] matrix_sdk_ui::room_list_service::Error),

    #[error("{0}")]
    Io(#[from] std::io::Error),

    #[error("{0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Http(#[from] reqwest::Error),

    #[error("{0}")]
    Other(String),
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

use serde::Serialize;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("toml parse: {0}")]
    TomlDe(#[from] toml::de::Error),
    #[error("toml write: {0}")]
    TomlSer(#[from] toml::ser::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("sqlite: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    #[error("workspace: {0}")]
    Workspace(String),
    #[error("mcp: {0}")]
    Mcp(String),
    #[error("provider: {0}")]
    Provider(String),
    #[error("token budget exceeded: need {need}, remaining {remaining}")]
    Budget { need: u64, remaining: u64 },
    #[error("{0}")]
    Other(String),
}

impl Error {
    pub fn ws(msg: impl Into<String>) -> Self {
        Error::Workspace(msg.into())
    }
}

// Tauri commands need errors that serialize to the frontend.
impl Serialize for Error {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

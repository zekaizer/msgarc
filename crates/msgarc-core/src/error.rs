use std::fmt;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    /// The configuration file is missing, malformed or inconsistent.
    Config(String),
    /// A file or process operation failed. The text says what was being done.
    Io(String, std::io::Error),
    Db(rusqlite::Error),
    /// A plugin failed or broke its contract.
    Plugin(crate::plugin::PluginError),
    /// The archive cannot hold more than 63 distinct restrictions.
    TooManyRestrictions,
    /// Another process holds the lock of the archive at this path.
    InUse(std::path::PathBuf),
    /// The job was asked to stop.
    Cancelled,
    /// The embed stage cannot go on: the endpoint failed, the model changed, or chunks do not fit.
    Embed(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Config(message) => write!(f, "configuration: {message}"),
            Error::Io(context, source) => write!(f, "{context}: {source}"),
            Error::Db(source) => write!(f, "database: {source}"),
            Error::Plugin(error) => write!(f, "{error}"),
            Error::TooManyRestrictions => write!(f, "more than 63 restrictions"),
            Error::Cancelled => write!(f, "cancelled"),
            Error::Embed(message) => write!(f, "embed: {message}"),
            Error::InUse(path) => {
                write!(f, "another msgarc process is working on {}", path.display())
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(_, source) => Some(source),
            Error::Db(source) => Some(source),
            Error::Config(_)
            | Error::Plugin(_)
            | Error::TooManyRestrictions
            | Error::InUse(_)
            | Error::Cancelled
            | Error::Embed(_) => None,
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(source: rusqlite::Error) -> Self {
        Error::Db(source)
    }
}

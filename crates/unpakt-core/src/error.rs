use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io error at {}: {source}", path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("refused: {0}")]
    Refused(String),
    #[error("refused: this is a source tarball, not a ready-to-run app")]
    SourceTarball,
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error(
        "conflict: `{command}` would be shadowed by {}; use --force or choose another command",
        by.display()
    )]
    Shadowed { command: String, by: PathBuf },
    /// Another installed app has the command.
    #[error(
        "conflict: the command `{command}` belongs to the app {app}; choose another name with \
         --command, or use --force to give it to this app"
    )]
    CommandTaken { command: String, app: String },
    /// The package itself, not the user, picked a security-sensitive command.
    #[error(
        "refused: a package may not take the command `{command}` by itself, because it is used \
         with passwords or keys; choose another name with --command, or use --command {command} \
         if you want this program to run as `{command}`"
    )]
    SensitiveCommand { command: String },
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("http error: {0}")]
    Http(String),
    #[error("parse error: {0}")]
    Parse(String),
    #[error("interrupted")]
    Interrupted,
    /// A risky install or update that the user may still accept by asking
    /// again with acceptance.
    #[error("refused: {0}")]
    NeedsAcceptance(String),
    /// A native install or update that needs the user's confirmation first.
    #[error("refused: {0}")]
    NeedsConsent(String),
    /// The system package manager failed or rejected the request.
    #[error("package manager error: {0}")]
    PackageKit(String),
    /// PackageKit cannot be reached.
    #[error("{0}")]
    PackageKitUnavailable(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Attaches the path an I/O operation was applied to.
pub trait IoResultExt<T> {
    fn at(self, path: impl AsRef<Path>) -> Result<T>;
}

impl<T> IoResultExt<T> for std::io::Result<T> {
    fn at(self, path: impl AsRef<Path>) -> Result<T> {
        self.map_err(|source| Error::Io {
            path: path.as_ref().to_path_buf(),
            source,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_attaches_path() {
        let err = std::fs::read("/definitely/not/here")
            .at("/definitely/not/here")
            .unwrap_err();
        assert!(
            matches!(err, Error::Io { ref path, .. } if path == Path::new("/definitely/not/here"))
        );
        assert!(
            err.to_string()
                .starts_with("io error at /definitely/not/here")
        );
    }
}

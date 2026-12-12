// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Independent consumer tests for skill parsing, selection and Host loading, with the platform
//! test paths the upstream cases use.

use std::path::{Path, PathBuf};

use ra_paths::AbsolutePathBuf;

/// Creates a platform-absolute [`PathBuf`] from a Unix-style absolute test path.
///
/// On Windows, `/tmp/example` maps to `C:\tmp\example`.
#[must_use]
pub fn test_path_buf(unix_path: &str) -> PathBuf {
    if cfg!(windows) {
        let mut path = PathBuf::from(r"C:\");
        path.extend(
            unix_path
                .trim_start_matches('/')
                .split('/')
                .filter(|segment| !segment.is_empty()),
        );
        path
    } else {
        PathBuf::from(unix_path)
    }
}

/// Converts already absolute test paths into [`AbsolutePathBuf`] values.
pub trait PathBufExt {
    /// Converts an already absolute path into an [`AbsolutePathBuf`].
    fn abs(&self) -> AbsolutePathBuf;
}

impl PathBufExt for Path {
    #[expect(clippy::expect_used)]
    fn abs(&self) -> AbsolutePathBuf {
        AbsolutePathBuf::from_absolute_path(self).expect("path should already be absolute")
    }
}

impl PathBufExt for PathBuf {
    fn abs(&self) -> AbsolutePathBuf {
        self.as_path().abs()
    }
}

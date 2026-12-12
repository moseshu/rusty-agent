// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! The system skills cache location and the host-supplied installer that fills it.
//!
//! Codex embeds its sample skills in its skills crate and installs them from the host service.
//! Those samples are product content, so here the host passes its installer to
//! [`crate::HostSkillsService::new_with_system_skills`]; the cache location stays shared.

use ra_paths::AbsolutePathBuf;
use thiserror::Error;

const SYSTEM_SKILLS_DIR_NAME: &str = ".system";
const SKILLS_DIR_NAME: &str = "skills";

/// Returns the on-disk cache location for system skills below an absolute home directory.
#[must_use]
pub fn system_cache_root_dir(codex_home: &AbsolutePathBuf) -> AbsolutePathBuf {
    codex_home
        .join(SKILLS_DIR_NAME)
        .join(SYSTEM_SKILLS_DIR_NAME)
}

/// Installs a host's system skills into [`system_cache_root_dir`] of the given home directory.
pub type SystemSkillsInstaller = fn(&AbsolutePathBuf) -> Result<(), SystemSkillsError>;

/// A failure while installing system skills.
#[derive(Debug, Error)]
pub enum SystemSkillsError {
    /// A filesystem operation failed.
    #[error("io error while {action}: {source}")]
    Io {
        /// The operation that failed.
        action: &'static str,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
}

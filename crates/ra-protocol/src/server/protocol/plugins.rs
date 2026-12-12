// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Plugin policy and product labels from the upstream coding-product protocol.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[non_exhaustive]
/// Declared installation availability, independent of installed or enabled state.
pub enum PluginInstallPolicy {
    #[serde(rename = "NOT_AVAILABLE")]
    /// The package is unavailable for installation.
    NotAvailable,
    #[serde(rename = "AVAILABLE")]
    /// The package may be selected for installation.
    Available,
    #[serde(rename = "INSTALLED_BY_DEFAULT")]
    /// The package is declared installed by default by its source policy.
    InstalledByDefault,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[non_exhaustive]
/// Declared authentication timing; this metadata performs no authentication.
pub enum PluginAuthPolicy {
    #[serde(rename = "ON_INSTALL")]
    /// Authentication is declared at installation time.
    OnInstall,
    #[serde(rename = "ON_USE")]
    /// Authentication is declared when the package is used.
    OnUse,
}

/// Upstream product restriction labels shared by plugin and skill metadata.
pub use ra_plugin::Product;

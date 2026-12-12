// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Product restriction labels shared by plugin and skill metadata.
//!
//! Codex keeps `Product` in its core protocol crate. This crate holds it instead because the
//! protocol crate here also carries the app server, which skills and plugin services do not need.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "lowercase")]
/// Upstream product restriction labels shared by plugin and skill metadata.
pub enum Product {
    #[serde(alias = "CHATGPT")]
    /// The `ChatGPT` metadata label.
    Chatgpt,
    #[serde(alias = "CODEX")]
    /// The coding-product metadata label.
    Codex,
    #[serde(alias = "ATLAS")]
    /// The Atlas metadata label.
    Atlas,
}
impl Product {
    /// Returns the upstream app-platform label without accessing an app service.
    #[must_use]
    pub fn to_app_platform(self) -> &'static str {
        match self {
            Self::Chatgpt => "chat",
            Self::Codex => "codex",
            Self::Atlas => "atlas",
        }
    }

    /// Recognizes a trimmed, case-insensitive product source name.
    #[must_use]
    pub fn from_session_source_name(value: &str) -> Option<Self> {
        let normalized = value.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "chatgpt" => Some(Self::Chatgpt),
            "codex" => Some(Self::Codex),
            "atlas" => Some(Self::Atlas),
            _ => None,
        }
    }

    /// Matches a product list; the shared contract treats an empty list as unrestricted.
    #[must_use]
    pub fn matches_product_restriction(&self, products: &[Product]) -> bool {
        products.is_empty() || products.contains(self)
    }
}

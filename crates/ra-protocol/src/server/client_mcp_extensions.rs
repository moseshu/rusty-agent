// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! MCP extensions an app-server client declares in `initialize`, bound to the threads it loads.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

/// Extension ID for the `openai/elicitation` modes.
pub const OPENAI_ELICITATION_EXTENSION_ID: &str = "openai/elicitation";
/// Extension ID for the legacy `openai/form` elicitation.
pub const OPENAI_FORM_EXTENSION_ID: &str = "openai/form";
/// Extension ID for standard MCP form elicitations that require user-entered input.
pub const OPENAI_STANDARD_FORM_INPUT_EXTENSION_ID: &str = "openai/standard-form-input";
/// Extension ID for MCP App UI rendering.
pub const MCP_APP_UI_EXTENSION_ID: &str = "io.modelcontextprotocol/ui";

/// Client extensions that must not be advertised to MCP servers.
const MCP_CLIENT_ONLY_EXTENSION_IDS: [&str; 1] = [OPENAI_STANDARD_FORM_INPUT_EXTENSION_ID];

/// MCP extensions supplied by the client that created a thread: Codex's `ClientMcpExtensions`.
///
/// Codex keeps a `HashMap`; an ordered map gives the same lookups with a stable iteration order.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ClientMcpExtensions {
    extensions: BTreeMap<String, Value>,
}

impl ClientMcpExtensions {
    /// Creates an extension set from trusted client declarations.
    pub fn new(extensions: impl IntoIterator<Item = (String, Value)>) -> Self {
        Self {
            extensions: extensions.into_iter().collect(),
        }
    }

    /// Returns whether the client declared the given extension.
    #[must_use]
    pub fn contains(&self, extension_id: &str) -> bool {
        self.extensions.contains_key(extension_id)
    }

    /// Returns the client's settings for the given extension.
    #[must_use]
    pub fn get(&self, extension_id: &str) -> Option<&Value> {
        self.extensions.get(extension_id)
    }

    /// Returns only client extensions that should be advertised to MCP servers.
    #[must_use]
    pub fn for_mcp_servers(&self) -> Self {
        Self::new(
            self.extensions
                .iter()
                .filter(|(id, _)| !MCP_CLIENT_ONLY_EXTENSION_IDS.contains(&id.as_str()))
                .map(|(id, settings)| (id.clone(), settings.clone())),
        )
    }

    /// Iterates over the extensions and their settings.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.extensions
            .iter()
            .map(|(id, settings)| (id.as_str(), settings))
    }

    /// Whether the set declares no extension.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.extensions.is_empty()
    }
}

/// Selects the MCP extensions supported here from those declared by the app-server client:
/// Codex's `client_mcp_extensions`.
///
/// Clients may declare unrelated extensions; only the trusted namespaces that are projected
/// downstream are kept. Within `openai/elicitation` only the `form` mode is kept: Codex's
/// `userVerification` mode is a host-owned Apps service capability with no counterpart here. The
/// legacy form capability is normalized into the same extension map.
pub(crate) fn client_mcp_extensions(
    extensions: Option<&Map<String, Value>>,
    legacy_openai_form_elicitation: bool,
) -> ClientMcpExtensions {
    let mut selected = extensions
        .into_iter()
        .flat_map(Map::iter)
        .filter(|(id, _)| {
            matches!(
                id.as_str(),
                OPENAI_FORM_EXTENSION_ID
                    | OPENAI_ELICITATION_EXTENSION_ID
                    | OPENAI_STANDARD_FORM_INPUT_EXTENSION_ID
                    | MCP_APP_UI_EXTENSION_ID
            )
        })
        .map(|(id, value)| (id.clone(), value.clone()))
        .collect::<BTreeMap<_, _>>();
    if let Some(settings) = selected
        .get_mut(OPENAI_ELICITATION_EXTENSION_ID)
        .and_then(Value::as_object_mut)
    {
        settings.retain(|key, _| key == "form");
    }
    if legacy_openai_form_elicitation {
        selected
            .entry(OPENAI_FORM_EXTENSION_ID.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    ClientMcpExtensions {
        extensions: selected,
    }
}

// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! `plugin/search` over local marketplaces.
//!
//! # Difference from the source
//!
//! The source also searches its remote plugin catalog when the session uses the Codex backend
//! account, stitches those results into the first page and pages through them with `cursor` and
//! `limit`; it reads shared plugin identities for that merge as well. This product has no such
//! account, so the source's API-key path is the only one: local results on a single page, never
//! a `nextCursor`, and `limit` is not consulted (the source applies it only to the remote page).

use std::collections::HashSet;

use ra_config::Feature;
use ra_paths::AbsolutePathBuf;
use ra_protocol::{frame::JsonRpcErrorObject, server::protocol as wire};

use super::super::{PluginServices, is_openai_curated_marketplace_name};
use super::{internal, marketplace_error, summary};

const MAX_LOCAL_PLUGIN_SEARCH_RESULTS: usize = 100;
const PLUGIN_SEARCH_NO_MATCH_RANK: usize = 6;

pub(super) async fn plugin_search(
    services: &PluginServices,
    params: wire::PluginSearchParams,
) -> Result<wire::PluginSearchResponse, JsonRpcErrorObject> {
    let wire::PluginSearchParams {
        search_term,
        scope,
        cwds,
        cursor,
        limit: _,
    } = params;
    let search_term = search_term.trim();
    let empty_response = || wire::PluginSearchResponse {
        data: Vec::new(),
        next_cursor: None,
    };
    if search_term.is_empty() {
        return Ok(empty_response());
    }

    let roots = cwds.unwrap_or_default();
    let config = services
        .config_manager
        .catalog_config(&roots)
        .await
        .map_err(|err| internal(format!("failed to reload config: {err}")))?;
    if !config.features.enabled(Feature::Plugins) {
        return Ok(empty_response());
    }

    // All local results are stitched into the first page; a later page has none.
    if cursor.is_some() {
        return Ok(empty_response());
    }

    let normalized_search_term = normalize_search_text(search_term);
    let mut local_results = Vec::new();
    if scope != Some(wire::PluginSearchScope::Workspace) {
        let plugins_input = config.plugins_config_input();
        let plugins_manager = services.plugins.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            plugins_manager.list_marketplaces_for_config(
                &plugins_input,
                &roots,
                /*include_openai_curated*/ true,
            )
        })
        .await
        .map_err(|err| internal(format!("failed to list marketplace plugins: {err}")))?
        .map_err(|err| marketplace_error(err, "list marketplace plugins"))?;

        for error in outcome.errors {
            tracing::warn!(
                marketplace_path = %error.path.as_path().display(),
                error = %error.message,
                "plugin/search skipped a local marketplace that could not be loaded"
            );
        }

        for marketplace in outcome.marketplaces {
            if !marketplace_matches_search_scope(&marketplace.name, scope) {
                continue;
            }
            for plugin in marketplace.plugins {
                local_results.push(plugin_search_result(
                    summary(plugin),
                    marketplace.name.clone(),
                    Some(marketplace.path.clone()),
                ));
            }
        }
    }

    let mut local_matches = Vec::new();
    let mut seen_local_plugin_identities = HashSet::new();
    for local_result in local_results {
        if plugin_search_match_rank(&local_result.plugin, &normalized_search_term).is_none() {
            continue;
        }
        let local_identity = if is_openai_curated_marketplace_name(&local_result.marketplace_name) {
            format!("curated:{}", local_result.plugin.name)
        } else {
            format!("plugin:{}", local_result.plugin.id)
        };
        if seen_local_plugin_identities.insert(local_identity) {
            local_matches.push(local_result);
        }
    }

    local_matches.sort_by_key(|result| {
        plugin_search_match_rank(&result.plugin, &normalized_search_term)
            .unwrap_or(PLUGIN_SEARCH_NO_MATCH_RANK)
    });
    local_matches.truncate(MAX_LOCAL_PLUGIN_SEARCH_RESULTS);
    Ok(wire::PluginSearchResponse {
        data: local_matches,
        next_cursor: None,
    })
}

/// Plugin discovery does not resolve effective activation, so all results explicitly report
/// `enabled: false`, regardless of their source or installation state.
fn plugin_search_result(
    mut plugin: wire::PluginSummary,
    marketplace_name: String,
    marketplace_path: Option<AbsolutePathBuf>,
) -> wire::PluginSearchResult {
    plugin.enabled = false;
    wire::PluginSearchResult {
        plugin,
        marketplace_name,
        marketplace_path,
    }
}

fn marketplace_matches_search_scope(
    marketplace_name: &str,
    scope: Option<wire::PluginSearchScope>,
) -> bool {
    let is_built_in = is_openai_curated_marketplace_name(marketplace_name)
        || matches!(
            marketplace_name,
            super::super::OPENAI_BUNDLED_MARKETPLACE_NAME
                | "openai-bundled-alpha"
                | "codex-official"
                | "openai-curated-remote"
                | "openai-primary-runtime"
        );

    match scope {
        None => true,
        Some(wire::PluginSearchScope::Global) => is_built_in,
        Some(wire::PluginSearchScope::Workspace) => false,
        Some(wire::PluginSearchScope::Personal) => !is_built_in,
    }
}

fn normalize_search_text(value: &str) -> String {
    let mut normalized = String::with_capacity(value.len());
    for character in value.to_lowercase().chars() {
        if character.is_alphanumeric() {
            normalized.push(character);
        } else if !normalized.is_empty() && !normalized.ends_with(' ') {
            normalized.push(' ');
        }
    }
    if normalized.ends_with(' ') {
        normalized.pop();
    }
    normalized
}

fn plugin_search_match_rank(plugin: &wire::PluginSummary, normalized_query: &str) -> Option<usize> {
    if normalized_query.is_empty() {
        return None;
    }

    let visible_name = normalize_search_text(
        plugin
            .interface
            .as_ref()
            .and_then(|interface| interface.display_name.as_deref())
            .unwrap_or_default(),
    );
    let internal_name = normalize_search_text(&plugin.name);
    let names = [&visible_name, &internal_name];
    let keywords = plugin
        .keywords
        .iter()
        .map(|keyword| normalize_search_text(keyword))
        .collect::<Vec<_>>();
    let joined_search_values = normalize_search_text(&format!(
        "{internal_name} {visible_name} {}",
        keywords.join(" ")
    ));

    [
        visible_name == normalized_query,
        internal_name == normalized_query,
        names.iter().any(|name| name.starts_with(normalized_query)),
        names.iter().any(|name| name.contains(normalized_query)),
        keywords.iter().any(|keyword| keyword == normalized_query),
        keywords
            .iter()
            .any(|keyword| keyword.contains(normalized_query))
            || joined_search_values.contains(normalized_query),
    ]
    .iter()
    .position(|matches| *matches)
}

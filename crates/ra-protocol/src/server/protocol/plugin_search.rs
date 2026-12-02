// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! `plugin/search` records. The source also stitches remote catalog results into these records;
//! this product searches only local marketplaces, so every response has one page.
#![allow(missing_docs, reason = "Retain source plugin search wire field names.")]

use ra_paths::AbsolutePathBuf;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::PluginSummary;

// Eq lets the parameters sit in the request enums, as PluginListParams does.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PluginSearchParams {
    pub search_term: String,
    pub scope: Option<PluginSearchScope>,
    pub cwds: Option<Vec<AbsolutePathBuf>>,
    pub cursor: Option<String>,
    pub limit: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum PluginSearchScope {
    Global,
    Workspace,
    Personal,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PluginSearchResponse {
    pub data: Vec<PluginSearchResult>,
    pub next_cursor: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PluginSearchResult {
    pub plugin: PluginSummary,
    pub marketplace_name: String,
    pub marketplace_path: Option<AbsolutePathBuf>,
}

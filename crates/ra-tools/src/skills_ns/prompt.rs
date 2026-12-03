// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Run-bound catalog contribution over the same executor cache as the namespace tools.

use std::num::NonZeroUsize;

use ra_core::{
    capability::{
        ContextProcessor, ContextProcessorRequest, ContextProcessorResult, ContextSummarizer,
    },
    error::Result,
    item::{ContentBlock, Message, MessageRole, ModelInputItem, RunItem, RunItemKind},
    state::RunId,
};

use super::{
    SkillToolAuthority, SkillToolAuthoritySelector, SkillToolContext,
    allocation::render_catalogs,
    render::{SkillMetadataBudget, skill_metadata_budget},
    warnings::bounded_warnings,
};

#[derive(Clone)]
pub(crate) struct SkillCatalogPrompt {
    context: SkillToolContext,
    run_id: Option<RunId>,
    context_window: Option<i64>,
    max_context_tokens: Option<NonZeroUsize>,
    include_skills_usage_instructions: bool,
    include_instructions: bool,
    host_surface: bool,
}

const OPEN_TAG: &str = "<skills_instructions>";
const CLOSE_TAG: &str = "</skills_instructions>";
const NO_HOST_SKILLS_BODY: &str =
    "\n## Host skills update\nNo host skills are currently available.\n";
const HIDDEN_HOST_SKILLS_BODY: &str = "\n## Host skills update\nHost skills are not listed automatically. Explicit skill mentions can still be resolved when available.\n";
const OMITTED_HOST_SKILLS_BODY: &str = "\n## Host skills update\nHost skills are available but omitted from the model-visible skills list because the skills context budget was exceeded.\n";

/// Rendered catalog fragments and whether every Host skill was cut by the metadata budget.
struct RenderedCatalogText {
    fragments: Option<String>,
    host_all_omitted: bool,
}

impl SkillCatalogPrompt {
    pub(super) fn new(context: SkillToolContext) -> Self {
        Self {
            context,
            run_id: None,
            context_window: None,
            max_context_tokens: None,
            include_skills_usage_instructions: false,
            include_instructions: true,
            host_surface: false,
        }
    }

    pub(crate) fn with_access_policy(
        mut self,
        policy: std::sync::Arc<dyn super::SkillExecutorAccessPolicy>,
    ) -> Self {
        self.context.access_policy = Some(policy);
        self
    }

    pub(crate) fn tools(
        &self,
    ) -> ra_core::error::Result<Vec<std::sync::Arc<dyn ra_core::tool::Tool>>> {
        Ok(vec![
            std::sync::Arc::new(super::SkillTool::new::<super::list::ListArgs>(
                super::list::TOOL_NAME,
                super::list::DESCRIPTION,
                self.context.clone(),
            )?),
            std::sync::Arc::new(super::SkillTool::new::<super::read::ReadArgs>(
                super::read::TOOL_NAME,
                super::read::DESCRIPTION,
                self.context.clone(),
            )?),
        ])
    }

    pub(crate) fn set_context_window(&mut self, context_window: Option<i64>) {
        self.context_window = context_window;
    }

    pub(crate) fn set_max_context_tokens(&mut self, max_context_tokens: NonZeroUsize) {
        self.max_context_tokens = Some(max_context_tokens);
    }

    pub(crate) fn include_usage_instructions(&mut self) {
        self.include_skills_usage_instructions = true;
    }

    pub(crate) fn exclude_instructions(&mut self) {
        self.include_instructions = false;
    }

    pub(crate) fn use_host_surface(&mut self) {
        self.host_surface = true;
    }

    pub(crate) async fn contribute_turn_input(
        &self,
        run: &ra_core::context::RunContext,
        input: &[ra_core::item::ModelInputItem],
        required: &[(String, Vec<String>)],
    ) -> ra_core::error::Result<Vec<ra_core::item::Message>> {
        let Some(run_id) = &self.run_id else {
            return Ok(Vec::new());
        };
        self.context
            .contribute_turn_input(run_id, run, input, required, self.host_surface)
            .await
    }

    fn metadata_budget(&self) -> SkillMetadataBudget {
        skill_metadata_budget(self.context_window, self.max_context_tokens)
    }

    pub(crate) fn token_budget(&self) -> usize {
        let providers = &self.context.providers;
        let count = usize::from(
            providers.has_executor_provider() && !self.context.executor_roots.is_empty(),
        ) + usize::from(providers.has_cloud_provider())
            + usize::from(providers.has_host_provider());
        super::catalog_prompt::fixed_prompt_token_budget(self.include_skills_usage_instructions)
            .saturating_mul(count)
            .saturating_add(self.metadata_budget().token_limit())
    }

    pub(crate) fn bind(&mut self, run_id: &RunId) {
        self.run_id = Some(run_id.clone());
    }

    pub(crate) async fn render(&self) -> Option<String> {
        self.render_text().await.fragments
    }

    async fn render_text(&self) -> RenderedCatalogText {
        let none = RenderedCatalogText {
            fragments: None,
            host_all_omitted: false,
        };
        // Codex lists no catalog at all when `skills.include_instructions` is off.
        if !self.include_instructions {
            return none;
        }
        let Some(run_id) = self.run_id.as_ref() else {
            return none;
        };
        let mut catalogs = Vec::new();
        for selector in [
            SkillToolAuthoritySelector::Executor,
            SkillToolAuthoritySelector::Cloud,
        ] {
            if self.host_surface {
                catalogs.push(super::catalog::SkillCatalog::default());
                continue;
            }
            let mut source = self.context.catalog_for_run(run_id, selector).await;
            source.entries.retain(|entry| {
                SkillToolAuthority::from_authority(&entry.authority)
                    .is_some_and(|authority| authority.selector() == selector)
            });
            catalogs.push(source);
        }
        let mut host = self.context.host_catalog_for_run(run_id).await;
        host.entries
            .retain(|entry| entry.authority.kind == super::catalog::SkillSourceKind::Host);
        let executor = &catalogs[0];
        let cloud = &catalogs[1];
        for catalog in [executor, cloud, &host] {
            for warning in bounded_warnings(&catalog.warnings) {
                tracing::warn!(%run_id, "{warning}");
            }
        }
        let rendered = render_catalogs(
            executor,
            cloud,
            &host,
            self.metadata_budget(),
            self.include_skills_usage_instructions,
        );
        let host_all_omitted = rendered.host.as_ref().is_some_and(|catalog| {
            catalog.report.included_count == 0 && catalog.report.omitted_count > 0
        });
        let mut fragments = Vec::new();
        for catalog in [rendered.executor, rendered.cloud, rendered.host]
            .into_iter()
            .flatten()
        {
            tracing::debug!(
                metadata_cost = catalog.metadata_cost(
                    self.metadata_budget(),
                    self.include_skills_usage_instructions
                ),
                total_count = catalog.report.total_count,
                included_count = catalog.report.included_count,
                omitted_count = catalog.report.omitted_count,
                "rendered skill catalog"
            );
            if let Some(warning) = catalog.report.warning_message() {
                tracing::warn!(%run_id, "{warning}");
            }
            if let Some(fragment) = catalog.into_fragment(self.include_skills_usage_instructions) {
                fragments.push(fragment.render());
            }
        }
        RenderedCatalogText {
            fragments: (!fragments.is_empty()).then(|| fragments.join("\n")),
            host_all_omitted,
        }
    }

    /// The developer message that advances the catalog retained in `input` to the current one,
    /// or `None` when the retained catalog is current.
    ///
    /// Ports Codex's `host_skills_world_state_section`. Codex compares a persisted snapshot;
    /// Rusty Agent compares the last catalog message retained in the model-visible history, so
    /// resume and compaction read the same source as the model.
    pub(crate) async fn history_update(&self, input: &[ModelInputItem]) -> Option<Message> {
        let previous = input.iter().rev().find_map(|item| {
            let ModelInputItem::Message(message) = item else {
                return None;
            };
            let [ContentBlock::Text(text)] = message.content() else {
                return None;
            };
            let text = text.text();
            (message.role() == MessageRole::Developer
                && text.trim_start().starts_with(OPEN_TAG)
                && text.trim_end().ends_with(CLOSE_TAG))
            .then_some(text)
        });
        let rendered = self.render_text().await;
        let wrap = |body: &str| format!("{OPEN_TAG}{body}{CLOSE_TAG}");
        let current = match rendered.fragments {
            Some(fragments) => fragments,
            None if rendered.host_all_omitted => wrap(OMITTED_HOST_SKILLS_BODY),
            // A catalog that was never shown needs no removal notice.
            None => {
                previous?;
                wrap(if self.include_instructions {
                    NO_HOST_SKILLS_BODY
                } else {
                    HIDDEN_HOST_SKILLS_BODY
                })
            }
        };
        (Some(current.as_str()) != previous).then(|| Message::developer(current))
    }
}

// Records catalog changes between model calls, as Codex's per-step world-state check does.
// Changes found when a turn starts are recorded by the host before the turn's prompt.
#[async_trait::async_trait]
impl ContextProcessor for SkillCatalogPrompt {
    async fn process_context(
        &self,
        request: ContextProcessorRequest,
        _summarizer: &dyn ContextSummarizer,
    ) -> Result<ContextProcessorResult> {
        let mut input = request.input().to_vec();
        let Some(message) = self.history_update(&input).await else {
            return Ok(ContextProcessorResult::new(input));
        };
        let suffix = request.suffix();
        let offset = if input.ends_with(suffix) {
            input.len() - suffix.len()
        } else {
            input.len()
        };
        input.insert(offset, ModelInputItem::Message(message.clone()));
        Ok(
            ContextProcessorResult::new(input).with_generated_items(vec![RunItem::new(
                request.record_id().clone(),
                RunItemKind::Message(message),
            )]),
        )
    }
}

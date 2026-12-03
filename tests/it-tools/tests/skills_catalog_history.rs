//! Host catalog updates recorded in history, with Codex's Host skills update notices.

use std::{
    num::NonZeroUsize,
    sync::{Arc, Mutex},
};

use ra_core::{
    item::{ContentBlock, Message, ModelInputItem},
    state::RunId,
};
use ra_tools::{
    capability::SkillsNsCapability,
    skills_ns::{SkillProvider, SkillProviders, catalog::*, provider::*},
};

const NO_HOST_SKILLS: &str = "<skills_instructions>\n## Host skills update\nNo host skills are currently available.\n</skills_instructions>";
const HIDDEN_HOST_SKILLS: &str = "<skills_instructions>\n## Host skills update\nHost skills are not listed automatically. Explicit skill mentions can still be resolved when available.\n</skills_instructions>";

struct HostProvider(Mutex<SkillCatalog>);

impl SkillProvider for HostProvider {
    fn list(&self, _query: SkillListQuery) -> SkillProviderFuture<'_, SkillCatalog> {
        Box::pin(async move { Ok(self.0.lock().unwrap().clone()) })
    }
    fn read<'a>(
        &'a self,
        request: SkillReadRequest<'a>,
    ) -> SkillProviderFuture<'a, SkillReadResult> {
        Box::pin(async move {
            Ok(SkillReadResult {
                resource: request.resource,
                contents: String::new(),
            })
        })
    }
}

fn host_entry(name: &str, description: &str) -> SkillCatalogEntry {
    SkillCatalogEntry::new(
        SkillPackageId(format!("host://{name}")),
        SkillAuthority::new(SkillSourceKind::Host, "host"),
        name,
        description,
        SkillResourceId::new(format!("/skills/{name}/SKILL.md")),
    )
}

fn catalog(entries: Vec<SkillCatalogEntry>) -> SkillCatalog {
    SkillCatalog {
        entries,
        ..SkillCatalog::default()
    }
}

fn capability(provider: &Arc<HostProvider>) -> SkillsNsCapability {
    SkillsNsCapability::host_catalog(
        SkillProviders::new().with_host_provider(Arc::clone(provider) as Arc<dyn SkillProvider>),
    )
    .unwrap()
    .with_catalog_history()
}

async fn update(capability: &SkillsNsCapability, history: &[ModelInputItem]) -> Option<String> {
    // Each call is its own run, so catalog sources are listed afresh.
    static RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let run = RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let run_id = RunId::new(format!("run-{run}"));
    capability
        .catalog_history_update(&run_id, history)
        .await
        .map(|message| match message.content() {
            [ContentBlock::Text(text)] => text.text().to_owned(),
            other => panic!("unexpected catalog content: {other:?}"),
        })
}

fn developer(text: &str) -> ModelInputItem {
    ModelInputItem::Message(Message::developer(text))
}

#[tokio::test]
async fn catalog_is_recorded_once_and_removal_is_announced() {
    let provider = Arc::new(HostProvider(Mutex::new(catalog(vec![host_entry(
        "lint",
        "INITIAL_DESCRIPTION",
    )]))));
    let capability = capability(&provider);

    let first = update(&capability, &[]).await.expect("initial catalog");
    assert!(first.contains("INITIAL_DESCRIPTION"), "{first}");
    let mut history = vec![
        developer(&first),
        ModelInputItem::Message(Message::user("hi")),
    ];
    assert_eq!(update(&capability, &history).await, None);

    provider
        .0
        .lock()
        .unwrap()
        .entries
        .push(host_entry("format", "RUNTIME_DESCRIPTION"));
    let second = update(&capability, &history)
        .await
        .expect("changed catalog");
    assert!(second.contains("RUNTIME_DESCRIPTION"), "{second}");
    history.push(developer(&second));
    assert_eq!(update(&capability, &history).await, None);

    provider.0.lock().unwrap().entries.clear();
    assert_eq!(
        update(&capability, &history).await.as_deref(),
        Some(NO_HOST_SKILLS)
    );
    history.push(developer(NO_HOST_SKILLS));
    assert_eq!(update(&capability, &history).await, None);
    // A catalog that was never shown needs no removal notice.
    assert_eq!(update(&capability, &[]).await, None);
}

#[tokio::test]
async fn catalog_outside_history_mode_records_nothing() {
    let provider = Arc::new(HostProvider(Mutex::new(catalog(vec![host_entry(
        "lint",
        "Lint code.",
    )]))));
    let capability = SkillsNsCapability::host_catalog(
        SkillProviders::new().with_host_provider(Arc::clone(&provider) as Arc<dyn SkillProvider>),
    )
    .unwrap();
    assert_eq!(update(&capability, &[]).await, None);
}

#[tokio::test]
async fn excluded_instructions_replace_a_shown_catalog_with_the_hidden_notice() {
    let provider = Arc::new(HostProvider(Mutex::new(catalog(vec![host_entry(
        "lint",
        "Lint code.",
    )]))));
    let shown = update(&capability(&provider), &[]).await.unwrap();
    let hidden = capability(&provider).without_catalog_instructions();

    assert_eq!(update(&hidden, &[]).await, None);
    let history = vec![developer(&shown)];
    assert_eq!(
        update(&hidden, &history).await.as_deref(),
        Some(HIDDEN_HOST_SKILLS)
    );
    assert_eq!(
        update(&hidden, &[developer(HIDDEN_HOST_SKILLS)]).await,
        None
    );
}

// Codex's omitted notice replaces only a missing fragment. A Host-only catalog renders with the
// Core policy, which keeps an empty listing, so the listing itself is recorded, as in Codex.
#[tokio::test]
async fn catalog_cut_entirely_by_the_budget_keeps_an_empty_core_listing() {
    let entries = (0..20)
        .map(|index| host_entry(&format!("skill-{index}"), &"long description ".repeat(40)))
        .collect();
    let provider = Arc::new(HostProvider(Mutex::new(catalog(entries))));
    let capability =
        capability(&provider).with_catalog_max_context_tokens(NonZeroUsize::new(1).unwrap());

    let listing = update(&capability, &[]).await.expect("empty listing");
    assert!(
        listing.ends_with("### Available skills\n</skills_instructions>"),
        "{listing}"
    );
    assert!(!listing.contains("skill-0"), "{listing}");
    assert_eq!(update(&capability, &[developer(&listing)]).await, None);
}

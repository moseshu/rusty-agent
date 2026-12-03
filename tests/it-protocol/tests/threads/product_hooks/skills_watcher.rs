// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Watched skill roots clear the skill cache and notify clients when they change on disk.

use super::*;

/// The source shortens its watcher throttle to this under test.
const TEST_THROTTLE: Duration = Duration::from_millis(50);

fn write_skill(root: &Path, name: &str, description: &str) {
    let skill_dir = root.join(name);
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n\n# Body\n"),
    )
    .unwrap();
}

async fn skill_descriptions(
    server: &Server,
    connection: &mut Connection,
    cwd: &Path,
    force_reload: bool,
) -> Vec<(String, String)> {
    let listed = server
        .call(
            connection,
            "skills/list",
            json!({"cwds":[cwd],"forceReload":force_reload}),
        )
        .await;
    listed["data"][0]["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|skill| {
            (
                skill["name"].as_str().unwrap().to_owned(),
                skill["description"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// A loaded thread's user skill root is watched: editing a skill there produces
/// `skills/changed`, and the next unforced `skills/list` reads the edit.
#[tokio::test]
async fn skills_changed_notification_is_emitted_after_skill_change() {
    let home = HooksHome::new();
    home.write_hooks("");
    let skills_root = home.path("skills");
    write_skill(&skills_root, "demo", "demo description");
    let (server, services) = refresh::server_with_plugins(&home).await;
    services.set_skills_watch_throttle_for_test(TEST_THROTTLE);
    let mut client = server.connect(1).await;
    let cwd = home.path("");

    let skills = skill_descriptions(&server, &mut client, &cwd, true).await;
    assert!(skills.contains(&("demo".to_owned(), "demo description".to_owned())));

    start_thread(&server, &mut client).await;
    write_skill(&skills_root, "demo", "updated");

    client.notification("skills/changed").await;
    let skills = skill_descriptions(&server, &mut client, &cwd, false).await;
    assert!(
        skills.contains(&("demo".to_owned(), "updated".to_owned())),
        "{skills:?}"
    );
}

/// Without a loaded thread nothing is watched, so an edit stays behind the skill cache.
#[tokio::test]
async fn skill_roots_are_not_watched_without_a_loaded_thread() {
    let home = HooksHome::new();
    home.write_hooks("");
    let skills_root = home.path("skills");
    write_skill(&skills_root, "demo", "demo description");
    let (server, services) = refresh::server_with_plugins(&home).await;
    services.set_skills_watch_throttle_for_test(TEST_THROTTLE);
    let mut client = server.connect(1).await;
    let cwd = home.path("");

    skill_descriptions(&server, &mut client, &cwd, true).await;
    write_skill(&skills_root, "demo", "updated");
    tokio::time::sleep(TEST_THROTTLE * 10).await;

    let skills = skill_descriptions(&server, &mut client, &cwd, false).await;
    assert!(
        skills.contains(&("demo".to_owned(), "demo description".to_owned())),
        "{skills:?}"
    );
}

/// Runtime extra roots set through `skills/extraRoots/set` are watched as they are set.
#[tokio::test]
async fn runtime_extra_root_changes_emit_skills_changed() {
    let home = HooksHome::new();
    home.write_hooks("");
    let extra = tempfile::tempdir().unwrap();
    let extra_root = extra.path().canonicalize().unwrap();
    write_skill(&extra_root, "runtime-skill", "initial");
    let (server, services) = refresh::server_with_plugins(&home).await;
    services.set_skills_watch_throttle_for_test(TEST_THROTTLE);
    let mut client = server.connect(1).await;
    let cwd = home.path("");

    server
        .call(
            &mut client,
            "skills/extraRoots/set",
            json!({"extraRoots":[extra_root]}),
        )
        .await;
    client.notification("skills/changed").await;
    let skills = skill_descriptions(&server, &mut client, &cwd, false).await;
    assert!(skills.contains(&("runtime-skill".to_owned(), "initial".to_owned())));

    write_skill(&extra_root, "runtime-skill", "edited");
    client.notification("skills/changed").await;
    let skills = skill_descriptions(&server, &mut client, &cwd, false).await;
    assert!(
        skills.contains(&("runtime-skill".to_owned(), "edited".to_owned())),
        "{skills:?}"
    );
}

/// Changes confined to the system skills cache do not notify.
#[tokio::test]
async fn system_skill_cache_changes_do_not_notify() {
    let home = HooksHome::new();
    home.write_hooks("");
    let skills_root = home.path("skills");
    write_skill(&skills_root, "demo", "demo description");
    let (server, services) = refresh::server_with_plugins(&home).await;
    services.set_skills_watch_throttle_for_test(TEST_THROTTLE);
    let mut client = server.connect(1).await;
    let cwd = home.path("");

    skill_descriptions(&server, &mut client, &cwd, true).await;
    start_thread(&server, &mut client).await;
    write_skill(&skills_root.join(".system"), "bundled", "bundled");
    tokio::time::sleep(TEST_THROTTLE * 10).await;
    while let Ok(queued) = client.written.try_recv() {
        let message = serde_json::to_value(queued.message()).unwrap();
        assert_ne!(
            message["method"], "skills/changed",
            "a system-cache-only batch must not notify"
        );
        client.passed.push_back(message);
    }

    // The same thread's watch still reports a change outside the system cache.
    write_skill(&skills_root, "demo", "updated");
    client.notification("skills/changed").await;
}

const INITIAL_SKILL_DESCRIPTION: &str = "INITIAL_HOST_SKILL_DESCRIPTION";
const RUNTIME_SKILL_DESCRIPTION: &str = "RUNTIME_HOST_SKILL_DESCRIPTION";

/// After a runtime skill root changes, the next turn carries the refreshed catalog once and an
/// unchanged follow-up adds nothing, as in the source's `host_skills.rs`.
#[tokio::test]
async fn host_skill_catalog_refreshes_once_when_skills_change() {
    let home = HooksHome::new();
    home.write_hooks(
        "[skills]\ninclude_instructions = true\n\n[skills.bundled]\nenabled = false\n",
    );
    let extra = tempfile::tempdir().unwrap();
    let extra_root = extra.path().canonicalize().unwrap().join("skills");
    write_skill(&extra_root, "initial-host-skill", INITIAL_SKILL_DESCRIPTION);
    let (server, services) = refresh::server_with_plugins(&home).await;
    services.set_skills_watch_throttle_for_test(TEST_THROTTLE);
    let mut client = server.connect(1).await;
    let thread = start_thread(&server, &mut client).await;
    let set_extra_roots = async |client: &mut Connection| {
        server
            .call(
                client,
                "skills/extraRoots/set",
                json!({"extraRoots": [extra_root]}),
            )
            .await;
        client.notification("skills/changed").await;
    };

    set_extra_roots(&mut client).await;
    home.script.answer("Done");
    server
        .run_turn(&mut client, &thread, "Initial catalog")
        .await;
    write_skill(&extra_root, "runtime-host-skill", RUNTIME_SKILL_DESCRIPTION);
    set_extra_roots(&mut client).await;
    home.script.answer("Done");
    server.run_turn(&mut client, &thread, "After install").await;
    home.script.answer("Done");
    server
        .run_turn(&mut client, &thread, "Unchanged follow-up")
        .await;

    let requests = home.script.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].system_instructions(),
        requests[1].system_instructions()
    );
    assert_eq!(
        requests[1].system_instructions(),
        requests[2].system_instructions()
    );
    let marker_counts = |marker: &str| {
        requests
            .iter()
            .map(|request| {
                request
                    .input()
                    .iter()
                    .filter_map(|item| match item {
                        ra_core::item::ModelInputItem::Message(message)
                            if message.role() == ra_core::item::MessageRole::Developer =>
                        {
                            Some(message)
                        }
                        _ => None,
                    })
                    .flat_map(ra_core::item::Message::content)
                    .filter_map(|block| match block {
                        ra_core::item::ContentBlock::Text(text) => Some(text.text()),
                        _ => None,
                    })
                    .map(|text| text.matches(marker).count())
                    .sum::<usize>()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(marker_counts(INITIAL_SKILL_DESCRIPTION), [1, 2, 2]);
    assert_eq!(marker_counts(RUNTIME_SKILL_DESCRIPTION), [0, 1, 1]);
    // Codex records turn-start catalog updates before the turn's prompt.
    let roles = |request: &ra_core::model::ModelRequest| {
        request
            .input()
            .iter()
            .filter_map(|item| match item {
                ra_core::item::ModelInputItem::Message(message) => Some(match message.role() {
                    ra_core::item::MessageRole::Developer => "catalog",
                    ra_core::item::MessageRole::User => "user",
                    _ => "other",
                }),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(roles(&requests[0]), ["catalog", "user"]);
    assert_eq!(
        roles(&requests[1]),
        ["catalog", "user", "other", "catalog", "user"]
    );
    assert_eq!(
        roles(&requests[2]),
        [
            "catalog", "user", "other", "catalog", "user", "other", "user"
        ]
    );
}

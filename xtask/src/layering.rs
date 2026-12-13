//! The `layering` gate: a direct-dependency allowlist, the four dependency-direction rules, and
//! the modern module layout.
//!
//! The rules come from the crate table in
//! the development plan and from
//! the project structure §1:
//!
//! 1. every crate may depend only on the internal crates its responsibility table allows;
//! 2. the **kernel** (`ra-core`, `ra-macros`, `ra-runtime`) depends on no reusable piece and no
//!    product;
//! 3. **reusable pieces** do not depend on products;
//! 4. **products depend on no other product**, and no framework crate references a product
//!    implementation;
//! 5. **no framework crate branches on a registered product name**.
//!
//! The first four inspect the dependency graph (**including transitive edges** — `ra-core -> X ->
//! ra-coding` is equally a violation, and checking direct dependencies alone would miss it); the
//! fifth inspects source.
//!
//! The layer table is an **allowlist**: creating an unregistered crate fails the gate outright.
//! That is deliberate — which layer a new crate belongs to is a decision that has to be made on
//! the spot, not deferred.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::process::Command;

use crate::gate::Outcome;
use crate::source;
use xtask::layering_policy::{ALLOW_MARKER, scan_product_references};

/// Which layer a crate belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layer {
    /// Kernel: framework machinery with zero business content.
    Kernel,
    /// General services: providers, sandboxes, sessions, and so on.
    Service,
    /// Reusable pieces: unchanged across businesses, needed by every product.
    Reusable,
    /// The reference product: business content.
    Product,
    /// Binary entry point. As the assembler, it may depend on products.
    Binary,
}

impl Layer {
    const fn label(self) -> &'static str {
        match self {
            Self::Kernel => "内核",
            Self::Service => "服务",
            Self::Reusable => "可复用件",
            Self::Product => "产品",
            Self::Binary => "二进制",
        }
    }

    /// Whether it belongs to the framework, as opposed to product content or the assembler.
    const fn is_framework(self) -> bool {
        matches!(self, Self::Kernel | Self::Service | Self::Reusable)
    }
}

/// The layer allowlist.
const LAYERS: &[(&str, Layer)] = &[
    ("ra-core", Layer::Kernel),
    ("ra-macros", Layer::Kernel),
    ("ra-runtime", Layer::Kernel),
    ("ra-model", Layer::Service),
    ("ra-prompt", Layer::Service),
    ("ra-context", Layer::Service),
    ("ra-uds", Layer::Service),
    ("ra-exec", Layer::Service),
    ("ra-execpolicy", Layer::Service),
    ("ra-paths", Layer::Service),
    ("ra-config", Layer::Service),
    ("ra-plugin", Layer::Service),
    ("ra-hooks-protocol", Layer::Service),
    ("ra-hooks", Layer::Service),
    ("ra-network-proxy", Layer::Service),
    ("ra-filesystem", Layer::Service),
    ("ra-file-watcher", Layer::Service),
    ("ra-executor-protocol", Layer::Service),
    ("ra-executor", Layer::Service),
    ("ra-http", Layer::Service),
    ("ra-aws-auth", Layer::Service),
    ("ra-keyring-store", Layer::Service),
    ("ra-secrets", Layer::Service),
    ("ra-login", Layer::Service),
    ("ra-tls", Layer::Service),
    ("ra-sandbox", Layer::Service),
    ("ra-session", Layer::Service),
    ("ra-mcp-protocol", Layer::Service),
    ("ra-mcp", Layer::Service),
    ("ra-mcp-runtime", Layer::Reusable),
    ("ra-protocol", Layer::Service),
    ("ra-eval", Layer::Service),
    ("ra-tools", Layer::Reusable),
    ("ra-patch", Layer::Reusable),
    ("ra-skills", Layer::Reusable),
    ("rusty-agent", Layer::Reusable),
    ("ra-coding", Layer::Product),
    ("ra-cli", Layer::Binary),
    ("xtask", Layer::Binary),
    // A binary by shape, but the layer rule is not what constrains it — a `Binary` may depend on a
    // product, and this one must not. Its two-entry row in [`ALLOWED_INTERNAL_DEPS`] is the actual
    // gate.
    ("minimal_agent", Layer::Binary),
    ("handoffs", Layer::Binary),
    ("custom_tools", Layer::Binary),
    ("structured_output", Layer::Binary),
    ("basic_agent", Layer::Binary),
    ("sessions", Layer::Binary),
    ("streaming", Layer::Binary),
    ("app_context", Layer::Binary),
    ("agents_as_tools", Layer::Binary),
    ("approvals", Layer::Binary),
    ("guardrails", Layer::Binary),
];

/// The direct internal dependencies each crate's responsibility table allows.
///
/// Layer rules catch an obvious inversion but not an edge like `ra-core -> ra-model`, where both
/// sides are framework yet the responsibilities are already backwards. This turns the development
/// plan's crate table into an allowlist; a new dependency has to answer why it belongs on that
/// boundary first. The planned orchestration crate is pre-registered and bound from day one.
///
/// **This table is the single source of truth for the dependency graph**; the graph in
/// the project structure §1 has to agree with it.
/// When they disagree this wins and the document is fixed on the spot — the whole point of an
/// allowlist is to eliminate the drift where the diagram says one thing and `Cargo.toml` another.
///
/// # `ra-runtime` depending only on `ra-core` is a promise, not an omission
///
/// The loop kernel does not know `ra-model`, `ra-prompt`, or `ra-context`. It can only reach a
/// model through a trait in `ra-core`, and prompt assembly and context compaction have to be
/// injected by the assembly layer. **The cost is** that the runner cannot simply call
/// `ra_prompt::Assembler::new()`; the capability has to be expressed as a `ra-core` contract
/// first. That is precisely the intent — wherever this proves unavoidable, the contract belonged
/// in the kernel all along, rather than the kernel learning about one concrete implementation.
const ALLOWED_INTERNAL_DEPS: &[(&str, &[&str])] = &[
    ("ra-network-proxy", &["ra-config", "ra-paths", "ra-tls"]),
    ("ra-core", &[]),
    ("ra-macros", &[]),
    // See above: this is dependency inversion, not something nobody got around to adding.
    ("ra-runtime", &["ra-core"]),
    // The facade assembles public APIs; it must never be a dependency of the kernel or services.
    (
        "rusty-agent",
        &[
            "ra-core",
            "ra-runtime",
            "ra-macros",
            "ra-model",
            "ra-session",
        ],
    ),
    ("ra-model", &["ra-core", "ra-http"]),
    ("ra-prompt", &["ra-core"]),
    ("ra-context", &["ra-core"]),
    // Socket location is shared with transports so every sandbox hides the same directory.
    ("ra-uds", &[]),
    (
        "ra-exec",
        &[
            "ra-core",
            "ra-uds",
            "ra-paths",
            "ra-filesystem",
            "ra-executor-protocol",
            // Codex's sandboxing crate consumes the managed proxy's sandbox context directly.
            "ra-network-proxy",
        ],
    ),
    // Codex's command execution policy: Starlark rules files, their evaluation and amendments. It
    // needs nothing from the framework — a decision is about command tokens, not tools or runs —
    // and stays a crate of its own so the Starlark interpreter is a dependency of the one product
    // that judges commands with it, not of the executor or the tool layer.
    ("ra-execpolicy", &["ra-paths"]),
    // Native and executor URI paths contain no framework or product dependencies.
    ("ra-paths", &[]),
    (
        "ra-config",
        &["ra-core", "ra-paths", "ra-filesystem", "ra-execpolicy"],
    ),
    ("ra-filesystem", &["ra-paths"]),
    ("ra-file-watcher", &[]),
    // Codex's plugin, core-plugin-common and utils/plugins: package models, identifiers and
    // namespace discovery over an environment filesystem. Hook event names come from the kernel and
    // the manifest candidates from the executor protocol, as Codex takes them from its protocol and
    // exec-server-protocol crates.
    (
        "ra-plugin",
        &[
            "ra-config",
            "ra-core",
            "ra-executor-protocol",
            "ra-filesystem",
            "ra-paths",
        ],
    ),
    ("ra-http", &["ra-tls"]),
    // Codex's aws-auth: AWS SDK credentials and SigV4 signing, with SDK HTTP routed through the
    // application client so network policy applies to metadata and STS traffic.
    ("ra-aws-auth", &["ra-http"]),
    // Codex's keyring-store: the OS keyring seam, with no framework knowledge.
    ("ra-keyring-store", &[]),
    // Codex's secrets: age-encrypted local files whose passphrases live in the keyring. Gateway
    // OAuth keeps its credentials here, isolated from other namespaces in file and key.
    ("ra-secrets", &["ra-keyring-store"]),
    // Codex's login crate, reduced to provider OAuth: token grants over route-aware HTTP and
    // gateway credentials kept in the secrets store. Account sign-in is not ported.
    ("ra-login", &["ra-http", "ra-keyring-store", "ra-secrets"]),
    ("ra-tls", &[]),
    ("ra-executor-protocol", &["ra-paths", "ra-filesystem"]),
    (
        "ra-executor",
        &[
            "ra-exec",
            "ra-paths",
            "ra-filesystem",
            "ra-config",
            "ra-executor-protocol",
            "ra-http",
        ],
    ),
    // The sandbox backends. `ra-core` alone: the local backend spawns its own processes — one-shot
    // and interactive alike — rather than going through `ra-exec`, because the environment policy,
    // resource ceilings and per-command fence that crate applies are this product's, not the
    // ported contract's, and inheriting them would change what a ported session does. Terminal
    // support kept to that rule and took no edge. Nor does the shell capability need one: it and its
    // tools live in `ra-tools` and reach a session only through `ra-core`'s protocol.
    ("ra-sandbox", &["ra-core"]),
    ("ra-session", &["ra-core"]),
    ("ra-mcp-protocol", &[]),
    // OAuth uses the shared executor HTTP interface, keyring and secrets stores, corresponding
    // to the exec-server, keyring-store and secrets dependencies of Codex rmcp-client.
    (
        "ra-mcp",
        &[
            "ra-mcp-protocol",
            "ra-core",
            "ra-config",
            "ra-paths",
            "ra-tls",
            "ra-http",
            "ra-executor",
            "ra-keyring-store",
            "ra-secrets",
        ],
    ),
    // The independent connection runtime binds MCP registrations to executor environments and
    // uses the existing MCP namespace's resource tools.
    (
        "ra-mcp-runtime",
        &[
            "ra-config",
            "ra-core",
            "ra-exec",
            "ra-executor",
            "ra-http",
            "ra-mcp",
            "ra-mcp-protocol",
            "ra-tools",
        ],
    ),
    // `ra-runtime` for the live thread whose turns the app server starts, steers and interrupts, as
    // Codex's app-server drives `codex-core`'s `CodexThread`. The server still runs no loop of its
    // own: the thread does, and the host builds it.
    (
        "ra-protocol",
        &[
            // Product labels shared with skill and plugin metadata, as Codex's app-server protocol
            // takes them from its core protocol crate.
            "ra-plugin",
            // Hook run records, which the hook engine reports with and Codex keeps in its core
            // protocol crate; the old protocol paths re-export them. Only the record crate, never
            // the engine, so the app server does not pull in hook execution.
            "ra-hooks-protocol",
            "ra-mcp-protocol",
            "ra-executor-protocol",
            "ra-config",
            "ra-core",
            "ra-runtime",
            "ra-session",
            "ra-uds",
            "ra-paths",
        ],
    ),
    (
        "ra-eval",
        &[
            "ra-core",
            "ra-runtime",
            "ra-model",
            "ra-protocol",
            "ra-session",
        ],
    ),
    // `ra-macros` is the schema derive (R2-2). Every crate that *declares* a tool needs it, and it
    // is a kernel crate with no dependencies of its own, so this widens nothing: the alternative is
    // hand-written JSON schemas that skip strict normalization and the typed decoder.
    //
    // `ra-patch` is the same shape as `ra-exec` and `ra-mcp` here: a service crate holding the work
    // that one tool entry point binds to. It arrived when `apply_patch` moved in, which is also
    // when the reusable-piece test stopped having an exception.
    //
    // `ra-filesystem` and `ra-paths` are service crates `ra-exec` already depends on. `exec_command`
    // decodes `additional_permissions` with Codex's `AdditionalPermissionProfile`, which
    // `ra-filesystem` ports, under the path base `ra-paths` provides, so a malformed request is
    // refused before any host policy runs, as Codex refuses it while parsing `ExecCommandArgs`.
    (
        "ra-tools",
        &[
            "ra-core",
            "ra-exec",
            "ra-mcp",
            "ra-macros",
            "ra-patch",
            "ra-filesystem",
            "ra-paths",
        ],
    ),
    // `ra-patch` parses and applies a text format and needs nothing from the framework to do it.
    // What it does need is `ra-core::compat`: a `PatchPlan` and a `CommittedPatchDelta` are records
    // that get persisted and read back by a build that may be older or newer, and a second
    // `SchemaVersion` / `Unknown` pair declared here would make "does this record need migrating"
    // answerable through `Compatibility` for a rollout line and not for a patch plan. The
    // dependency buys the compat vocabulary and nothing else — no runtime, no tool contract.
    ("ra-patch", &["ra-core"]),
    // Codex's skills crate and the Host loading half of its skills extension. It builds catalogs for
    // the skills namespace in `ra-tools`, so it sits beside that reusable piece rather than below
    // it; it reads configuration layers and environment filesystems the way Codex's extension
    // reads its config and exec-server crates.
    (
        "ra-skills",
        &[
            "ra-config",
            "ra-core",
            "ra-exec",
            "ra-filesystem",
            "ra-paths",
            "ra-plugin",
            "ra-tools",
        ],
    ),
    // The hook run records of Codex's core protocol crate, shared by the hook engine and the app
    // server so that neither depends on the other. Records only: event names from the kernel and
    // absolute source paths.
    ("ra-hooks-protocol", &["ra-core", "ra-paths"]),
    // Codex's hooks crate: configured hook discovery, trust, matchers, command and MCP execution.
    // It reads configuration layers and plugin hook sources the way Codex's crate reads its config
    // and plugin crates, spawns handler processes through `ra-exec` as Codex does through its
    // process utilities, and reports runs with the records of `ra-hooks-protocol`.
    (
        "ra-hooks",
        &[
            "ra-config",
            "ra-core",
            "ra-exec",
            "ra-hooks-protocol",
            "ra-paths",
            "ra-plugin",
        ],
    ),
    // `ra-macros` is gone from this list: it was here only for the `apply_patch` input schema, and
    // that tool now lives in `ra-tools`. `ra-patch` stays — the dangerous-action detector reads a
    // `PatchPlan` to produce approval facts, without applying anything.
    (
        "ra-coding",
        &[
            "ra-network-proxy",
            "ra-plugin",
            "ra-skills",
            "ra-hooks",
            "ra-config",
            "ra-http",
            "ra-aws-auth",
            "ra-keyring-store",
            "ra-secrets",
            "ra-login",
            "ra-filesystem",
            "ra-executor",
            "ra-core",
            "ra-model",
            "ra-runtime",
            "ra-prompt",
            "ra-context",
            "ra-exec",
            "ra-mcp",
            "ra-mcp-runtime",
            "ra-patch",
            "ra-tools",
            "ra-protocol",
            "ra-execpolicy",
            "ra-paths",
            "ra-file-watcher",
        ],
    ),
    ("ra-cli", &["ra-coding", "ra-protocol", "ra-eval"]),
    ("xtask", &[]),
    // `examples/minimal_agent` claims that a third party can build a working agent out of the
    // kernel alone. This row is what makes the claim mechanical rather than aspirational: the day
    // someone reaches for `ra-tools` or `ra-coding` to finish the example, this gate fails and names
    // the capability that has to move into a `ra-core` contract instead. Widening it is not a fix —
    // it is the admission that the extension surface has a hole. See MVP acceptance item 6b.
    ("minimal_agent", &["ra-core", "ra-runtime"]),
    ("structured_output", &["ra-core", "ra-model", "ra-runtime"]),
    ("basic_agent", &["rusty-agent"]),
    ("sessions", &["rusty-agent"]),
    ("streaming", &["rusty-agent"]),
    ("app_context", &["rusty-agent"]),
    ("agents_as_tools", &["rusty-agent"]),
    ("approvals", &["rusty-agent"]),
    ("guardrails", &["rusty-agent"]),
    ("handoffs", &["rusty-agent"]),
    // Like `structured_output` above, `custom_tools` predates the facade and consumes the shipped
    // adapter through the lower-level crates directly.
    (
        "custom_tools",
        &["ra-core", "ra-macros", "ra-runtime", "ra-model"],
    ),
];

fn layer_of(name: &str) -> Option<Layer> {
    LAYERS
        .iter()
        .find(|(crate_name, _)| *crate_name == name)
        .map(|(_, layer)| *layer)
}

/// Runs the gate.
pub(crate) fn run() -> Outcome {
    let graph = match workspace_graph() {
        Ok(graph) => graph,
        Err(err) => return Outcome::Fail(vec![format!("读取 cargo metadata 失败：{err}")]),
    };

    let mut violations = Vec::new();

    // An unregistered crate is stopped first: without a layer there is no way to judge its
    // dependencies.
    for name in graph.keys() {
        if layer_of(name).is_none() {
            violations.push(format!(
                "crate `{name}` 未登记层级——请在 xtask/src/layering.rs 的 LAYERS 里决定它属于哪一层"
            ));
        }
    }
    if !violations.is_empty() {
        return Outcome::Fail(violations);
    }

    violations.extend(check_declared_boundaries(&graph));
    violations.extend(check_dependencies(&graph));
    let (product_violations, exemptions) = check_product_references(&graph);
    violations.extend(product_violations);
    violations.extend(check_module_layout());

    let exempted = if exemptions == 0 {
        String::new()
    } else {
        format!("（{exemptions} 处 `{ALLOW_MARKER}` 显式例外）")
    };
    Outcome::from_violations(
        violations,
        format!(
            "{} 个 crate，依赖边界与现代模块布局全部满足{exempted}",
            graph.len()
        ),
    )
}

/// Since Rust 2018 a submodule no longer needs `mod.rs`. Using `foo.rs` plus `foo/` throughout
/// keeps the entry visible at a glance in a file listing and avoids two layouts coexisting
/// indefinitely.
fn check_module_layout() -> Vec<String> {
    let crates = source::workspace_root().join("crates");
    source::rust_files(&crates)
        .into_iter()
        .filter(|file| file.file_name().is_some_and(|name| name == "mod.rs"))
        .map(|file| {
            format!(
                "{}：禁止旧式 `mod.rs`，请迁移为同级 `foo.rs + foo/`",
                source::relative(&file),
            )
        })
        .collect()
}

/// Checks the direct-dependency boundaries declared entry by entry in the crate table.
fn check_declared_boundaries(graph: &Graph) -> Vec<String> {
    let allowed: BTreeMap<&str, BTreeSet<&str>> = ALLOWED_INTERNAL_DEPS
        .iter()
        .map(|(name, deps)| (*name, deps.iter().copied().collect()))
        .collect();
    let mut violations = Vec::new();

    for (name, deps) in graph {
        let Some(expected) = allowed.get(name.as_str()) else {
            violations.push(format!(
                "crate `{name}` 缺直接依赖白名单——请在 ALLOWED_INTERNAL_DEPS 登记"
            ));
            continue;
        };
        for dep in deps {
            if !expected.contains(dep.name.as_str()) {
                violations.push(format!(
                    "{name} 直接依赖了职责表未允许的 {} [{}]——若这是新契约，先更新 crate 边界文档与白名单",
                    dep.name, dep.kind,
                ));
            }
        }
    }

    violations
}

// ---------------------------------------------------------------------------
// dependency graph
// ---------------------------------------------------------------------------

/// One internal dependency.
struct Dep {
    name: String,
    /// `normal` / `dev` / `build`. Dev dependencies are bound too: bypassing layering in a test
    /// is still bypassing it.
    kind: String,
}

/// The internal dependency graph: crate name -> the internal crates it depends on directly.
type Graph = BTreeMap<String, Vec<Dep>>;

fn workspace_graph() -> Result<Graph, String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let output = Command::new(cargo)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(source::workspace_root())
        .output()
        .map_err(|e| e.to_string())?;

    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }

    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|e| e.to_string())?;
    let packages = json
        .get("packages")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "metadata 里没有 packages 数组".to_owned())?;

    let names: BTreeSet<String> = packages
        .iter()
        .filter_map(|p| p.get("name").and_then(serde_json::Value::as_str))
        .map(ToOwned::to_owned)
        .collect();

    let mut graph = Graph::new();
    for package in packages {
        let Some(name) = package.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let deps = package
            .get("dependencies")
            .and_then(serde_json::Value::as_array)
            .map(|deps| {
                deps.iter()
                    .filter_map(|d| {
                        let dep_name = d.get("name").and_then(serde_json::Value::as_str)?;
                        // Only internal crates matter; third-party dependencies are outside
                        // layering.
                        if !names.contains(dep_name) {
                            return None;
                        }
                        Some(Dep {
                            name: dep_name.to_owned(),
                            kind: d
                                .get("kind")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("normal")
                                .to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        graph.insert(name.to_owned(), deps);
    }

    Ok(graph)
}

/// Every internal crate reachable from `start`, each with a path that reaches it.
fn reachable(graph: &Graph, start: &str) -> BTreeMap<String, Vec<String>> {
    let mut seen: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut queue = VecDeque::new();
    queue.push_back((start.to_owned(), vec![start.to_owned()]));

    while let Some((current, path)) = queue.pop_front() {
        let Some(deps) = graph.get(&current) else {
            continue;
        };
        for dep in deps {
            if seen.contains_key(&dep.name) || dep.name == start {
                continue;
            }
            let mut next = path.clone();
            next.push(dep.name.clone());
            seen.insert(dep.name.clone(), next.clone());
            queue.push_back((dep.name.clone(), next));
        }
    }
    seen
}

/// The dependency side of rules 1 through 3.
///
/// **Direct violations are listed before transitive ones**: one wrong `Cargo.toml` dependency
/// explodes into a dozen transitive violations downstream and buries the single line that needs
/// editing. Root cause first, so reading the first entry is enough to fix it.
fn check_dependencies(graph: &Graph) -> Vec<String> {
    let mut direct = Vec::new();
    let mut transitive = Vec::new();

    for (name, deps) in graph {
        let Some(layer) = layer_of(name) else {
            continue;
        };

        // Direct dependency: the kind is available, which makes the message more useful.
        for dep in deps {
            let Some(dep_layer) = layer_of(&dep.name) else {
                continue;
            };
            if let Some(rule) = forbidden(layer, dep_layer) {
                direct.push(format!(
                    "{}（{}）依赖了 {}（{}）[{}]：{rule}",
                    name,
                    layer.label(),
                    dep.name,
                    dep_layer.label(),
                    dep.kind,
                ));
            }
        }

        // Transitive dependency: checking only direct edges would miss ra-core -> X -> ra-coding.
        for (target, path) in reachable(graph, name) {
            let Some(target_layer) = layer_of(&target) else {
                continue;
            };
            let is_direct = deps.iter().any(|d| d.name == target);
            if is_direct {
                continue; // already reported above
            }
            if let Some(rule) = forbidden(layer, target_layer) {
                transitive.push(format!(
                    "{}（{}）经 {} 传递依赖了 {}（{}）：{rule}",
                    name,
                    layer.label(),
                    path.join(" -> "),
                    target,
                    target_layer.label(),
                ));
            }
        }
    }

    direct.extend(transitive);
    direct
}

/// Whether `from` depending on `to` is a violation; if so, returns the rule it breaks.
///
/// Only the explicitly forbidden combinations are encoded; **no total order is invented**.
/// `ra-eval` (a service) depending on `ra-runtime` (kernel) and `ra-coding` (a product) depending
/// on `ra-runtime` (kernel) are both legal, which shows the layers were never comparable in one
/// direction to begin with.
const fn forbidden(from: Layer, to: Layer) -> Option<&'static str> {
    match (from, to) {
        (Layer::Kernel, Layer::Reusable | Layer::Product) => {
            Some("铁律 1：内核不依赖可复用件与产品")
        }
        (Layer::Reusable, Layer::Product) => Some("铁律 2：可复用件不依赖产品"),
        (Layer::Product, Layer::Product) => Some("铁律 3：产品之间零依赖"),
        (Layer::Service, Layer::Product) => Some("铁律 3 推论：框架服务层不依赖产品"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// source side: the `use` of rule 3 and the product-name branching of rule 4
// ---------------------------------------------------------------------------

/// A product name appearing in a framework crate, whether as a `use` or as a string branch.
///
/// Returns the violations plus the number of explicit exemptions allowed through. That count goes
/// into the summary output: it can only grow one entry at a time, and every CI run shows whether
/// it did.
fn check_product_references(graph: &Graph) -> (Vec<String>, usize) {
    let root = source::workspace_root();
    let products: Vec<_> = LAYERS
        .iter()
        .filter_map(|(name, layer)| (*layer == Layer::Product).then_some(*name))
        .collect();
    let mut violations = Vec::new();
    let mut exemptions = 0_usize;

    for name in graph.keys() {
        let Some(layer) = layer_of(name) else {
            continue;
        };
        if !layer.is_framework() {
            continue; // the product itself and ra-cli may name the product
        }

        let src = root.join("crates").join(name).join("src");
        for file in source::rust_files(&src) {
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let scan = scan_product_references(&text, &products);
            exemptions += scan.exemptions();
            for violation in scan.violations() {
                violations.push(format!(
                    "{}:{}：框架 crate `{}`（{}）违反产品隔离：{}。\
                     协议词汇确实撞名时使用 `// {ALLOW_MARKER} <alias> = <理由>`",
                    source::relative(&file),
                    violation.line(),
                    name,
                    layer.label(),
                    violation.message(),
                ));
            }
        }
    }

    (violations, exemptions)
}

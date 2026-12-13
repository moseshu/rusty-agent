# rusty-agent

[![CI](https://github.com/moseshu/rusty-agent/actions/workflows/ci.yml/badge.svg)](https://github.com/moseshu/rusty-agent/actions/workflows/ci.yml)
[![Windows](https://github.com/moseshu/rusty-agent/actions/workflows/windows.yml/badge.svg)](https://github.com/moseshu/rusty-agent/actions/workflows/windows.yml)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
![MSRV 1.99.1](https://img.shields.io/badge/rustc-1.99.1-orange.svg)

**A Rust agent framework that ports the
[OpenAI Agents SDK](https://github.com/openai/openai-agents-python) contract and the local
machinery of [Codex](https://github.com/openai/codex) into reusable, layered crates.**

rusty-agent is for applications that need to own their agent loop instead of delegating it to
a hosted runtime: the tool execution, session history, approval policy, sandboxing, and choice
of model provider all stay in your process and under your types. A deployable agent is a single
native binary with no interpreter or garbage collector on the execution path.

## Highlights

- **The Agents SDK model, in Rust.** Agents, tools, handoffs, agents as tools, guardrails,
  structured output, sessions, streaming, and human-in-the-loop approvals with resumable
  checkpoints. Public contracts follow `openai-agents-python`, and its test cases are ported
  where they apply.
- **Model providers.** One provider-neutral model contract with adapters for OpenAI Responses,
  OpenAI Chat Completions, Anthropic Messages, and OpenAI-compatible endpoints.
- **Typed tools.** `#[tool]` turns a sync or async function into a tool with a generated input
  schema and typed decoding. Approval, timeout, failure, and guardrail handling run through
  the same lifecycle as handwritten `Tool` implementations.
- **MCP.** Clients for stdio and Streamable HTTP, in-process tool servers, a connection runtime
  with catalog caching and reconnection, and OAuth login whose credentials live in the OS
  keyring, with a local file fallback.
- **Sandboxed execution.** Local process and background-job execution with Seatbelt (macOS) and
  bubblewrap (Linux) confinement, a Docker backend, and a Starlark command policy ported from
  Codex `execpolicy`.
- **Context and sessions.** Token budgeting, compaction, and bounded tool output, together with
  durable session logs that support resume, fork, and checkpoints.
- **Extensibility mechanisms from Codex.** Configured hooks, skills, and plugin packages. On
  `main`, these and the MCP connection runtime are standalone crates, so agents other than the
  bundled coding agent can use them.
- **Reference product.** `ra-coding` is a coding agent built on the framework crates, with an
  app-server protocol for hosting it.

## Quick start

Add the facade crate from a release tag (the crates are not on crates.io yet):

```toml
[dependencies]
rusty-agent = { git = "https://github.com/moseshu/rusty-agent", tag = "v0.3.0" }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Define a tool and an agent, and then run it with a configured provider:

```rust
use std::sync::Arc;
use rusty_agent::prelude::*;

/// Return a greeting for a named person.
#[tool]
fn greet(name: String) -> String {
    format!("Hello, {name}!")
}

async fn hello(models: ProviderRegistry) -> Result<()> {
    let runner = AgentRunner::new(Arc::new(models));
    let agent = AgentSpec::builder()
        .id(AgentId::new("greeter"))
        .name("Greeter")
        .instructions("Greet Rust briefly. Use the greeting tool if helpful.")
        .tool(Arc::new(greet::tool()?))
        .build()?;
    let result = runner.run(agent, "Greet Rust.").await?;
    println!("{}", result.final_text());
    Ok(())
}
```

[`examples/basic_agent`](examples/basic_agent/README.md) shows how to build the
`ProviderRegistry` for OpenAI Responses and how to add sessions, application context, and
streaming. Every example has an offline mode that needs no credentials:

```bash
cargo run -p basic_agent -- --check
```

The [example index](examples/README.md) covers function tools, structured output, sessions,
streaming, application context, handoffs, agents as tools, approvals, and guardrails. CI runs
every example's offline check.

## Project status

- **Released:** `v0.3.0`, tagged on 2026-10-22, with the kernel, providers, tools, MCP clients,
  sessions, sandboxing, and the `rusty-agent` facade.
- **On `main`:** ongoing extraction of the mechanisms the coding agent proved out into
  reusable crates (`ra-plugin`, `ra-skills`, `ra-hooks`, `ra-mcp-runtime`, and their record
  crates), together with work toward the next release.
- **Stability:** each crate's documentation declares its public surface `Stable`, `Evolving`,
  or `Internal`. A `Stable` surface changes incompatibly only in a new `0.x` version, and
  [MIGRATION.md](MIGRATION.md) explains every such change.

## Architecture

Each crate sits in one layer, and dependencies point only downward. CI enforces the direction,
including transitive edges, against an allowlist of each crate's internal dependencies.

| Layer | Crates | Role |
| --- | --- | --- |
| Kernel | `ra-core`, `ra-runtime`, `ra-macros` | Types and contracts, the agent loop, and the `#[tool]` macros. The kernel contains no business vocabulary. |
| Services | `ra-model`, `ra-prompt`, `ra-context`, `ra-session`, `ra-exec`, `ra-execpolicy`, `ra-sandbox`, `ra-mcp`, `ra-hooks`, `ra-plugin`, `ra-config`, `ra-protocol`, `ra-eval`, ... | Providers, prompt assembly, context management, session storage, process execution, sandboxes, MCP clients, hooks, configuration, the control protocol, and replay evaluation. |
| Reusable components | `ra-tools`, `ra-patch`, `ra-skills`, `ra-mcp-runtime`, `rusty-agent` | General tools, V4A patches, skill loading, the MCP connection runtime, and the facade. |
| Product | `ra-coding` | The reference coding agent. It is a consumer of the framework, not a part of it. |

[`examples/minimal_agent`](examples/minimal_agent/README.md) shows that a custom model and
tool need only `ra-core` and `ra-runtime`.

Observability uses Rust `tracing`. The framework sends no telemetry to OpenAI or any other
service; the host application chooses its subscribers and exporters.

## Relationship to upstream

rusty-agent **ports** rather than redesigns. Where `openai-agents-python` or Codex already
implements a capability, the Rust code carries over its public surface, defaults, merge
order, errors, and lifecycle semantics. It changes the representation only where Rust
ownership, async execution, or persistence requires it, and documents each material
deviation.

- **openai-agents-python** (MIT) is the source for the provider-neutral framework contract.
- **Codex** (Apache-2.0) is the source for local implementations: sandboxing, command policy,
  MCP connections and OAuth, hooks, skills, plugins, and coding-product behavior.
- OpenAI account machinery (ChatGPT sign-in, subscription authentication) is out of scope and is
  not ported.

Every ported file names its upstream revision in a header, and a CI gate checks those headers
against [NOTICE](NOTICE). [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) covers the
MIT-licensed material, including the text carried verbatim.

## Engineering practices

- Behavior tests live in a separate `tests/` workspace with one test host per crate, so the
  main dependency graph contains no test-only crates.
- `cargo xtask all` runs the repository gates: dependency layering, public API baselines and
  extension safety, source attribution, no inline tests, schema and prompt stability, token
  budgets, the feature matrix, the test workspace, and sandbox parity.
- CI runs formatting, Clippy with warnings denied (default and all features), rustdoc, the
  offline examples, the gates on Linux with Docker, a Windows job, and a `cargo-deny` audit.

## Building

Requires Rust 1.99.1, which `rust-toolchain.toml` pins.

```bash
cargo check --workspace
cargo xtask all
```

A command is confined only if the platform's sandbox backend actually works: Seatbelt on
macOS, bubblewrap on Linux. This command reports what will confine commands on this machine
and then proves it by deliberately writing outside the workspace and reaching for the network:

```bash
cargo run -p ra-cli --bin ra -- doctor sandbox
```

It exits non-zero when it cannot conclude that this machine confines a command, and its output
distinguishes "not confined" from "could not be checked."

## Upgrading

[MIGRATION.md](MIGRATION.md) lists every incompatible change to a `Stable` surface and how to
adapt, release by release. Its `Unreleased` section collects changes on `main` as they land.
Take every crate from the same tag: crates from two tags are two copies of `ra-core`, and their
types do not interoperate.

## Acknowledgements

This project stands on two OpenAI open-source projects:

- The [OpenAI Agents SDK for Python](https://github.com/openai/openai-agents-python) defines
  the framework contract. Much of the sandbox subsystem is translated from it, and its
  model-facing prompts are carried verbatim. Its MIT notice is in
  [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
- [Codex](https://github.com/openai/codex) supplies the local implementation model.
  [NOTICE](NOTICE) lists every file adapted from it and the upstream revision.

## License

Apache-2.0. See [LICENSE](LICENSE).

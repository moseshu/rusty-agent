# Migration guide

Each crate documents whether its surface is `Stable`, `Evolving`, or `Internal`. A `Stable`
surface changes incompatibly only in a new `0.x` release, and every such change is listed here
with what to do about it. Upgrade all crates together: crates from two tags are two copies of
`ra-core`, and their types do not interoperate.

## Unreleased

### Rust 1.99.1 is the minimum supported version

Every crate now declares `rust-version = "1.99.1"`, matching the toolchain pinned in
`rust-toolchain.toml` and used by CI. It was 1.91, and 1.94.1 for `ra-aws-auth`, `ra-coding` and
`ra-cli`. Build with Rust 1.99.1 or later; older compilers stop with a version error.

### Skills move to `ra-skills`

Skill parsing, selection and Host skill loading moved from `ra_coding::skills` into the new
`ra-skills` crate. Existing `ra_coding::skills` paths keep compiling with the same meaning, and
`Product` moved from `ra-protocol` into `ra-plugin` with the old path re-exported. These paths now
name product types rather than re-exports:

- `ra_coding::skills::HostSkillsService` wraps `ra_skills::HostSkillsService`. Its `new` and
  `new_with_restriction_product` still install the coding product's bundled sample skills; the
  shared service installs none unless a host passes an installer to
  `ra_skills::HostSkillsService::new_with_system_skills`. Use `shared()` to reach the shared
  service.
- `SkillConfig`, `SkillConfigRule`, `SkillConfigRuleSelector` and `SkillConfigRules`, the
  native-path Host rules, and the `SkillDiscoveryConfig` builder that takes them stay in
  `ra_coding::skills`, with unchanged signatures (including the `const` builder methods) and exact
  path matching. The builder produces `ra_skills::SkillDiscoveryConfig` (`to_shared()`), whose
  `with_config_rules` takes
  `ra_config::SkillConfigRules`, for example from `ra_config::skill_config_rules_from_stack`.
- `ra_coding::skills::PluginSkillRoot` is an alias for `ra_skills::SelectedPluginSkillRoot`, named
  apart from the plugin skill root record `ra_plugin::PluginSkillRoot`.

`ra_skills::collect_explicit_skill_mentions` takes `SkillSelectionInput` views; the
`ra_coding::skills` function keeps its `&[UserInput]` signature.

### The hook engine moves to `ra-hooks`

Configured hook discovery, trust, matchers, command and MCP handler execution and output parsing
moved from `ra_coding::hooks` into the new `ra-hooks` crate. Every existing `ra_coding::hooks`
path, including the `matcher`, `output_parser`, `timing` and `trust` modules and the `test-api`
facade, re-exports the same type, so no code needs to change. The product bridge
(`ProductHookRuntime`, `ProductHookSession` and the related types) stays in `ra_coding::hooks`.

The hook run records `HookRunSummary`, `HookStartedEvent`, `HookCompletedEvent`,
`HookOutputEntry`, `HookOutputEntryKind`, `HookRunStatus`, `HookSource`, `HookScope`,
`HookHandlerType`, `HookExecutionMode` and `HookTrustStatus` moved from `ra-protocol` into the
new `ra-hooks-protocol` crate, which depends only on `ra-core` and `ra-paths`.
`ra_protocol::server::protocol` and `ra_hooks::protocol` re-export the same types, so
`ra-protocol` does not depend on the hook engine.
`ra_protocol::server::protocol::HookPromptFragment` stays in `ra-protocol` and remains a
different type from `ra_hooks::HookPromptFragment`, as before.

### The MCP connection runtime and OAuth can be used without the coding product

Hosts can use `ra_mcp_runtime::McpRegistrationContext` to build registrations from resolved
configuration and `McpRuntime` to own connections, discover inventory and resolve MCP tools. `ra_coding::mcp::CodingMcpRuntime` retains its constructor, methods,
and app-server status subscription. The existing `ra_coding::mcp` paths for
`McpServerConfig` and `McpRuntimeServer` re-export the runtime types. Inventory and authentication
records live in `ra-mcp-protocol` and keep their app-server and OAuth re-exports.

`ra_mcp::oauth` provides login and credential storage behind the existing `oauth` feature.
It uses the shared executor HTTP client interface so that local and executor-routed OAuth
retain the same transport behavior. Hosts can start interactive login using `McpOAuthLogin` and
select stored credentials for connections using `OAuthConnectionPolicy`. Existing `ra_coding::mcp::oauth` paths remain
available, including the product's login targets and app-server authentication status
conversion. OAuth credential-lock diagnostics now use `ra_mcp::oauth` tracing targets.

### Hook event names in management responses

The `eventName` values in `plugin/read` and `hooks/list` now use Codex v2 spellings such as
`sessionStart` and `preToolUse`. Update clients that consumed the earlier snake_case values.
Rust callers constructing `PluginHookSummary` or `HookMetadata` use
`ra_protocol::server::protocol::hook_notification::HookEventName` for `event_name`.
Hook keys retain their existing spelling.

### Local MCP HTTP headers helpers

Coding-product Streamable HTTP registrations now run the configured `http_headers_helper` in the
local product working directory. The helper inherits the allowlisted MCP environment and returns
a JSON object of header names and string values. Startup and reconnect each own their helper
credentials. A helper invocation is limited to ten seconds and 64 KiB of standard output.
The local product registry rejects `ExecutorOnly` registrations before creating a transport
or resolving host credentials. Executor-owned connections require remote MCP transport support.

Helper values override same-name headers. Explicit Authorization keeps precedence. Helper
credentials are scoped to the configured origin, and the transport stops redirects. A rejected
POST (401 or 403) can refresh the helper and replay once when its effective headers change.
Concurrent rejections share the refresh. A Bearer insufficient-scope challenge, unchanged headers
or a failed refresh preserves the original response. Tool catalogs for helper connections continue
to bypass the shared startup cache.

Rust supplies the local process launcher through `McpHttpParams::with_http_headers_helper`.
The product reports the helper's exit status, startup error kind, or ten-second timeout. Raw
callback errors, script output and command text are excluded from the diagnostic. Custom
direct reqwest factories cannot enforce the helper's redirect rule and are incompatible with
this option. Routed product connections use the existing no-redirect HTTP pool. The Python-style
`with_auth` option stays available, with its explicit Authorization taking precedence. Stored
OAuth credentials connect as described under the MCP OAuth sections.

All coding-product MCP registrations use `startup_timeout_sec` for initialize and separately for
the first complete tools/list, with a 30-second default. The startup catalog is fetched at first
discovery or inventory in this runtime. If configuration changes before the first listing on a
reused connection, that listing uses the refreshed startup timeout. Notification-driven relists
use the current startup timeout for each page and for the complete listing. Ordinary requests
retain their existing deadlines regardless of whether a helper is configured. Framework callers
use the session defaults unless they set `McpClientOptions::with_startup_timeout`.

### Coding MCP reuses startup tool catalogs

The coding product keeps up to 32 shared startup tool catalogs per MCP runtime for 30 minutes. A
configured server with `startup_readiness = "catalog"` can reuse a shared snapshot while a new
registry entry connects. The default `startup_readiness = "connection"` waits for live discovery
on a new entry. When an existing entry reconnects, its last live catalog remains available in
either mode, including for servers that opt out of sharing. Tool calls wait for the current
connection.

Catalogs are partitioned by server name, transport and credential policy. Host-resolved HTTP
bearer environment values participate in the existing connection fingerprint, as in Codex. HTTP
route changes retain the existing connection reuse rules. OAuth and header-helper connections
remain outside this cache.

The first successful live discovery or inventory on a connection also seeds its startup cache. The
handshake sends no extra `tools/list`, and stop or replacement cancels in-flight discovery.
Shared snapshots omit tool annotations and use the current filters and approval policy. Servers
can opt out with `codex/tool-catalog-cache: { "cacheable": false }`. An older connection cannot
replace a newer published catalog.

Configured product connections reuse their last complete live listing. To enable notification-driven
refresh for local stdio and Streamable HTTP servers, set `mcp_tool_list_changed = true` in
`[features]`. It defaults to false, as in Codex, and is configured through the product settings.
With the feature enabled, a new connection accepts only shared startup snapshots published with
notification tracking. `notifications/tools/list_changed` invalidates the notifying connection's
shared startup snapshot. The next model discovery or inventory refreshes its live catalog with the
current `startup_timeout_sec`. Concurrent readers share the relist. A notification during pagination
restarts the listing once. Failure retains the last complete catalog and delays retry by five seconds.
Later live refreshes stay with their connection. Reloading configuration with a different feature
setting replaces the enabled connection, as in Codex. Replacing a connection cancels its discovery.

The product fetches the initial catalog on first discovery or inventory. Codex fetches it as part
of connection startup. Initial discovery keeps the client's tools/list timeout and diagnostic.
Concurrent readers share initialization, and a reader that retries a failed first listing gets a
fresh startup deadline. Notification refresh has its own deadline, including time waiting for the
refresh lock.

Live tool bindings retain their captured declarations. If a notification refresh changes the
catalog, new calls through an older binding fail before dispatch. An equivalent listing preserves
calls, including when tools are returned in a different order, and an already admitted call can
finish. The framework's explicit `cache_tools_list` option and manually registered runtime servers
retain their existing listing semantics.
`McpToolCatalog::fetch_for_revision` provides a guarded listing for the product. A superseded
listing cannot update the client's schema cache used for tool calls.

For configured coding-product servers, a tool advertised from a startup cache is prepared
against the live catalog before approval or dispatch. The model-facing name stays fixed. The
live definition supplies schema, annotations and request metadata. If the tool has been removed,
filtered out or hidden, the call fails before reaching the server. A failed startup retains its
original diagnostic. Product approval recovery checks the saved declaration digest and approval
mode when the original request captured a digest. Live and older approval records without a
digest can resume through startup-cache bindings under the existing invocation identity checks.
Call preparation reads the last published live catalog, initializing it on demand if this is
the connection's first listing. Discovery and inventory reads handle pending tool-list change
notifications. Cached and live product calls use the same MCP client validation for required
arguments after any required product approval and before dispatch.

Other hosts can use `McpToolCatalog::prepare_tool` with their own connection lifecycle and approval
policy. It resolves a regular advertised tool against a complete live catalog and applies the
SDK's required-argument check. Hosts that approve before validating can use
`McpToolCatalog::bind_advertised_tool` to resolve the live declaration and use the client's
standard validation on invocation.

### Experimental feature catalog and runtime defaults

App servers with `PluginServices` now answer Codex's `experimentalFeature/list` and
`experimentalFeature/enablement/set`. Both use the exclusive `config` queue and are available
without opting into the experimental API. The list reports metadata and effective state from the
local feature registry, in registry order. The optional `threadId` scopes the list to a loaded
coding thread's working directory and retains its session flags over freshly loaded disk and
managed layers. A list without `threadId` uses configuration without project discovery.

Set merges the supplied canonical, supported keys into process-local defaults. It logs and skips
other keys and returns the accepted entries. Explicit configuration and managed requirements take
precedence. The defaults also appear in `config/read` without changing the reported file layers
or origins. As in Codex, `config/read` uses a non-project scope unless the client provides a
`cwd`. A nonempty update refreshes the live API-key model discovery policy for explicit provider
catalogs and waits for loaded threads to apply the product's existing user-config
refresh for hooks. Other plugin and MCP consumers use their existing invalidation path. Catalog
discovery uses the live policy on subsequent lookups and refreshes. A running turn retains its
captured catalog snapshot.

The background rollout migration flag has a local registry entry and accepts a runtime
default. Its upstream one-shot worker requires Codex's paginated rollout migration, for which
rusty-agent has no corresponding worker. Keys such as `mcp_connection_sharing`,
`mcp_lazy_stdio_startup`, and `daybreak_program_propagation` are absent from the local registry
and receive the same warning and skip as other unsupported keys.

`ClientRequest` and `PluginManagementRequest` gain `ExperimentalFeatureList` and
`ExperimentalFeatureEnablementSet` variants. Their parameter, response, and feature metadata
records are exported from `ra_protocol::server::protocol`.

### `configRequirements/read` reports managed requirements

App servers with PluginServices now answer Codex's `configRequirements/read`. It is a shared read
of the `config` queue, like `config/read`, and takes no parameters. The answer carries
`supportsIndependentSpeedModes: true`, because Fast and Ultra Fast requirements are enforced
separately, and `requirements`, which is `null` when the composed requirement set is empty after
excluding account settings. The requirements use Codex's field names and mappings: an external sandbox
requirement has no wire sandbox mode, a disabled web search is always selectable, managed hooks
report `timeoutSec`, and `sqliteHome`, `logDir` and `modelCatalogJson` are `file:` URIs.

The answer omits Codex's allowed login methods, CLI credential store and ChatGPT backend URL.
A managed configuration that sets only `chatgpt_base_url` returns `requirements: null`. With no
login restriction to report, an absent requirement set stays `null`, as in Codex when every login
method is allowed.

`ClientRequest::ConfigRequirementsRead` and `PluginManagementRequest::ConfigRequirementsRead` are
new variants. `ConfigRequirementsReadResponse` and `ConfigRequirements` are exported from
`ra_protocol::server::protocol`, and their nested records are exported from its new
`config_requirements` module. An `account/read` request now stands in for an unknown method in the
request-deserialization regression.

### Retry policies see every non-cancelled model failure

The runner used to reject any model failure whose `Recoverability` was not `Retryable` before it
asked the retry policy. It now asks the policy about every failure except a cancellation, as the
OpenAI Agents SDK does: a rejected request, an invalid credential, a model behavior or refusal
error, and caller or configuration errors reach `ModelRetryPolicy::evaluate` too. The attempt cap,
cancellation, already-published stream events, dispatched tools and adapter-reported unsafe replays of
a streamed call still stop a retry before the policy is consulted.

| Change | Who is affected | What to do |
| --- | --- | --- |
| A policy is asked about non-transient failures | Hosts with a custom `ModelRetryPolicy` that retries whatever reaches it | Return `RetryDecision::no_retry()` unless `context.error().is_retryable()` to keep the previous behavior |
| `RetryAfterPolicy` retries any failure that carries a server delay, and `ProviderSuggestedRetryPolicy` any failure the adapter positively suggests | Hosts using those built-in policies | Wrap them in a policy that checks `is_retryable()` first if only transient failures should be retried |

`NeverRetryPolicy` and `NetworkErrorRetryPolicy` behave as before. `RunConfig::with_model_retry_recovery`
is new and optional; runs without it are unaffected.

### Retry attempt numbers start at one, and adapters are asked before the retry budget is checked

Retry attempts are now numbered as the OpenAI Agents SDK numbers them. `ModelRetryAdviceRequest::attempt`
and `RetryPolicyContext::attempt` report the failed attempt's number within the retry budget, and the
first failure is `1` instead of `0`. A retry that does not consume the budget does not advance it, so
the number is not a count of requests sent. For a model call that enters the runner's retry
evaluation, the runner now asks `Model::get_retry_advice` once for every failure that was not
cancelled, even when the budget is zero or spent, or no retry policy is configured; it used to ask
only when the policy was about to be consulted. A policy is still asked only while the budget lasts,
so these changes add no retries.

| Change | Who is affected | What to do |
| --- | --- | --- |
| Attempt numbers seen by adapters and policies are one higher | Custom `ModelRetryPolicy` or `Model::get_retry_advice` implementations that compare `attempt()` | Add one to the compared value, or read `attempt() - 1` as the old number |
| Adapters are asked about every non-cancelled failure that enters retry evaluation | Adapters that count or meter advice requests | Count failures, not expected retries |
| `RetryBackoff::base_delay(n)` and `delay(n, ..)` take the one-based number: `1` is the wait before the first retry, and `0` is read as `1` | Hosts that call `RetryBackoff` directly | Add one to the number passed in |

The runner's own zero-based attempt index is unchanged where it was already visible: in persisted
retry-recovery message IDs and the generation span's `retry.attempt`.

### Unsafe replay is approved explicitly, as in the Agents SDK

Replay protection now follows the OpenAI Agents SDK's contract. `RetryDecision::with_replay_approval`
and `RetryDecision::replay_approved` are removed: they let a policy replay a request continuing
provider-held state whose replay safety the adapter left unknown, which the SDK does not allow. In
their place, `RetryDecision::with_unsafe_replay_approval` and `approves_unsafe_replay` port the SDK's
`approve_unsafe_replay`. For a non-streaming call, a failure the adapter marked `ReplaySafety::Unsafe`
now reaches the retry policy instead of being refused before it; an ordinary retry still does not
replay it, and the approval does. A streamed failure the adapter marked unsafe is still refused
before the policy runs. A request continuing provider-held state is replayed when the adapter called
the failure safe, or when the policy approved a failure the adapter marked unsafe, and never when its
replay safety is unknown.

`RetryPolicyContext` gains
`with_continuation`, `continuation`, `is_stateful_request`, `replay_safety` and `response_started`;
`RetryAdvice` and `NormalizedProviderError` gain `with_response_started` and `response_started`, and
`stamp_response_started` marks a provider error that failed after the response began. The OpenAI
Responses WebSocket adapter marks a failure after the first response event this way.

| Change | Who is affected | What to do |
| --- | --- | --- |
| `with_replay_approval` and `replay_approved` are removed | Custom `ModelRetryPolicy` implementations that called them | Call `with_unsafe_replay_approval` to replay a failure the adapter marked unsafe; a stateful request with unknown replay safety can no longer be approved |
| Non-streaming unsafe failures reach the policy | Custom policies that retry whatever reaches them | Nothing to change: an ordinary retry still does not replay them |
| The OpenAI Responses and Chat models call a replay safe when the endpoint sent `x-should-retry: true`, or answered a request continuing provider-held state with 408, 409, 429 or 5xx, unless the error already carries a verdict | Policies that relied on such a stateful failure staying `Unknown` | Nothing to change for the built-in policies; a custom policy that must not replay these should decline them |

### Retry backoff follows the Agents SDK's schedule

`RetryBackoff` now computes the OpenAI Agents SDK's delays. With nothing configured, the first retry
waits 0.25 seconds instead of 0.5 and the delay doubles up to 2 seconds instead of 8. Jitter scales
the scheduled delay by `[0.875, 1.125]`, and the ceiling applies afterwards; it used to scale it by
`[0.75, 1.0]`. A delay the endpoint asked for is waited out exactly, however long, and zero retries
at once; such a delay used to be honored only within 60 seconds, and zero fell back to the
schedule. A multiplier is used as given when it is zero or more, including one below 1 and
infinity, which the ceiling bounds; it used to be raised to 1, and an infinite one fell back to 2. A
negative or `NaN` multiplier, which the SDK rejects when its settings are built, is treated as
unset because the Rust builder cannot fail. A `Retry-After` date that has already passed now reads
as zero instead of as no delay.

| Change | Who is affected | What to do |
| --- | --- | --- |
| `DEFAULT_INITIAL_DELAY` is 250 ms and `DEFAULT_MAX_DELAY` is 2 s | Hosts that retry with the default backoff | Set `RetryBackoffSettings` to keep the old 500 ms and 8 s |
| Jitter can lengthen a delay by up to 12.5%, within the ceiling; `JitterSample::ZERO` now gives the shortest delay, and the new `JitterSample::MIDPOINT`, which `JitterSample::default` returns, gives the scheduled one | Callers of `RetryBackoff::delay` that pass a fixed sample | Pass `JitterSample::MIDPOINT` for the unjittered delay, or turn jitter off |
| Runner retries that use jitter can now wait up to 12.5% longer than scheduled, still within the ceiling; there is no setting for the old shorten-only jitter | Hosts that retry with jitter on, the default, and need a delay no longer than scheduled | Turn jitter off with `RetryBackoffSettings::with_jitter(false)` |
| `MAX_HONORED_RETRY_AFTER` is removed and endpoint delays are no longer capped | Hosts that relied on the 60-second cap | Return a `RetryDecision` delay of your own from the policy to bound the wait |
| An endpoint delay of zero, including a past `Retry-After` date, retries at once | Hosts that expected the schedule after such an answer | Return a delay from the policy if a pause is still wanted |
| Multipliers from 0 up are used as given | Hosts that set a multiplier below 1 or an infinite one | Set 1 or a finite value to keep the old behavior |

### Summary requests stream, as Codex's compaction does

The runner now sends a context-summary request, for a thread's history compaction and for a
run-scoped compaction alike, through `Model::stream_response` and drains it to its terminal
response, as Codex's `drain_to_completed` sends its compaction request. It used `get_response`.
Nothing the stream carries before the terminal response reaches a subscriber or the thread. A
stream that closes before its terminal response fails with a behavior error. Retry evaluation
reports the request as streaming, so an adapter's `Unsafe` verdict on a failed summary stream is
final before the policy runs, as for sampling. The coding product's compaction retry policy also
retries a summary stream that closed early or could not be decoded, as Codex retries
`CodexErr::Stream`.

| Change | Who is affected | What to do |
| --- | --- | --- |
| Summaries go through `stream_response` | Custom `Model` implementations that answer summaries only from `get_response` | Answer the same request from `stream_response`, ending with `ModelStreamEvent::Completed` |
| A summary stream without a terminal response fails | Models whose streams end without `Completed` | End every successful stream with `Completed` |

### The Responses provider leaves retries to the runner when the runner owns them

The runner now tells the adapter, on every attempt, which of the adapter's own retries to skip, as
the OpenAI Agents SDK does around each attempt.
`ModelRequest::should_disable_provider_managed_retries` is set on an explicit zero retry budget; on
every retry the runner schedules while a policy and a nonzero budget are installed; on every retry
of a request continuing provider-held state; and on the first attempt of such a request when a
policy and a nonzero budget let the runner retry it.
`ModelRequest::should_disable_websocket_pre_event_retries` is set on an explicit zero budget, and
when the budget is nonzero and the policy reports `ModelRetryPolicy::retries_safe_transport_errors`,
which `NetworkErrorRetryPolicy`, `ProviderSuggestedRetryPolicy` and combinations of them report. The
OpenAI Responses provider obeys both: it skips its `request_max_retries` HTTP retries, and its
WebSocket reconnects before the first event, returning ordinary WebSocket failures to the runner
without replaying them over HTTP. HTTP 426 still negotiates HTTP transport. A summary that a
run-scoped context processor sends once, without runner retries, is marked only under an explicit
zero budget. The Chat Completions and Anthropic adapters had no retries of their own and are
unaffected; the coding product keeps Codex's nested HTTP request retry budget.

| Change | Who is affected | What to do |
| --- | --- | --- |
| A Responses provider built with `with_http_client(.., request_max_retries)` no longer retries a 5xx or transport failure on the runner's retries, or at all under `max_retries = 0` | Hosts relying on both the runner's and the transport's retries | Raise the runner's retry budget, or call `OpenAiResponsesProvider::with_independent_transport_retries` to keep the transport's own |
| With a policy that retries transport failures, or a zero budget, ordinary WebSocket failures return to the runner without reconnecting or replaying over HTTP | Hosts using `with_websocket` with such a policy | Let the runner's budget and policy decide retries, or call `with_independent_transport_retries` to keep the transport's reconnects and fallback |
| `ModelRetryPolicy` gains `retries_safe_transport_errors` and `retries_all_transient_errors`, both defaulting to `false` | Custom policies that retry transport failures | Override `retries_safe_transport_errors` to return `true` so the runner takes the reconnects over |

### The coding product retries WebSocket failures from the turn, as Codex does

The coding product's Responses WebSocket returns failures before the first event to the turn's
retry loop. Once the loop has spent `stream_max_retries`, product recovery can switch the session
to HTTPS, preserve the server's retry deadline, and emit a warning before retrying with a fresh
budget. Summary requests end when their own retry budget is spent.

| Change | Who is affected | What to do |
| --- | --- | --- |
| `ModelRetryRecovery` can switch transport after budget exhaustion and report retries using request context | Hosts that install a retry recovery | Return `TransportFallback` from `switch_to_fallback_transport` after activating a fallback. Override `report_retry` to customize notifications for the request. |
| A Responses provider can delegate WebSocket recovery to its host | Hosts of the Responses adapter | Use `with_runner_transport_fallback` and call the provider's session switch from the recovery hook |
| The product reports `Reconnecting... n/max` and warns when the budget triggers HTTPS fallback | Clients of the coding product | Expect release builds to suppress the first retry only while the session uses WebSocket |

### Responses can say they do not end the turn, as Codex reads them

The coding product enables `OpenAiResponsesProvider::with_end_turn_signals` and installs
`response_continues_turn` through `RunConfig::with_model_follow_up`. A `response.completed` with
`end_turn: false` or a `response.incomplete` with reason `interrupted` settles from the items
that finished streaming. The product samples again in the same turn and can reuse its WebSocket
connection with the new response ID. The default provider follows the OpenAI Agents SDK and
reports every `response.incomplete` as a failure.

| Change | Who is affected | What to do |
| --- | --- | --- |
| The product supports server-requested follow-up sampling | Hosts opting into Codex Responses behavior | Enable the provider option and install the Responses follow-up rule in the runtime |
| Both continuation frames keep the product turn open | Clients of the coding product | Expect another model call in the same turn |

### OpenAI retry advice follows the Agents SDK

The OpenAI Chat Completions and Responses models now use the Agents SDK's generic HTTP retry
advice. A rejected Responses WebSocket upgrade uses the same HTTP status and header rules.
A WebSocket disconnect after sending but before the first response event can recommend a retry
without a replay-safety verdict when the request has no provider-held continuation, even with
`store: true`. A provider-held continuation or a started response keeps the replay veto.
Other explicit vetoes still apply. A transient pre-send WebSocket failure, such as a connect
timeout, can recommend a safe retry. The advice reason is the error message.
`x-should-retry` decides first; a failure with no status suggests a retry; a 408, 409, 429 or 5xx
suggests one whatever its error code, so a context overflow reported with those statuses is now
suggested; a failure with only a server delay carries the delay without a suggestion; anything else
gets no advice, where it used to get `suggested = false`. The runtime replays a stateless request
whose safety is unknown as it replayed a safe one, so retry decisions only change for policies that
read `suggested` or `replay_safety`.

| Change | Who is affected | What to do |
| --- | --- | --- |
| Generic HTTP advice derives replay safety from response evidence | Custom policies that read `RetryPolicyContext::replay_safety` | Expect `Unknown` when the provider gives no replay verdict for a stateless request |
| A non-retryable status without a delay gets no advice instead of `suggested = false` | Combinations relying on `ProviderSuggestedRetryPolicy` vetoing such failures | Expect no veto; another policy in an `any` combination may now retry them |
| A 429 or 5xx is suggested even with a context-overflow code | Hosts using `ProviderSuggestedRetryPolicy` | Add a policy that declines context overflows if they should not be retried |
| `NormalizedProviderError::map_source` | Adapters adding evidence to an error they built | Use it instead of wrapping the provider error, so later restatements keep the evidence |

The Responses WebSocket advice also follows the rest of the SDK's WebSocket branches. These failures
are the ones whose advice changes:
- A disconnect while sending the request is treated like one after sending.
- A send timeout, or a read timeout before the first response event, recommends a retry without a
  verdict, or refuses it as unsafe for a request with a provider-held continuation. Before, the
  verdict followed the transport's own replay boundary, so a stored stateless request was refused.
- An `error` frame before the first response event reporting `server_is_overloaded`, or a
  `server_error` with no code, recommends a retry without a verdict for any continuation. Other
  such frames get no advice, even with a status, headers, or a code Codex reads as a 503.
- A handshake that fails without a response status or a disconnect, such as a malformed response,
  a refused connection or a TLS failure, gets no advice instead of a suggested retry.
- A request ended or refused because the provider was closed remains a caller error and gets
  `suggested = false` with `ReplaySafety::Unsafe` as the local equivalent of the SDK's abort
  veto. The streaming runner stops before invoking a retry policy and rules out budget-exempt
  recovery retries and transport fallback.

| Change | Who is affected | What to do |
| --- | --- | --- |
| Pre-response WebSocket error frames without a transient code get no advice | Policies relying on HTTP status rules for Codex error frames | Read `NormalizedProviderError::status_code` in the policy |
| WebSocket handshake failures without a status or disconnect get no advice | Hosts using `ProviderSuggestedRetryPolicy` alone | Add `NetworkErrorRetryPolicy` to retry network failures |

### Product threads take web search from their configuration, provider and model

A coding thread built from a product configuration now declares hosted web search as Codex does:
`web_search` sets the preferred mode and requirements' `allowed_web_search_modes` the modes it may
fall back to; `[tools.web_search]` supplies the context size, allowed domains and location; the
provider's capabilities narrow the modes; and each turn's model decides whether image results are
requested. Before, these threads used the host's default settings: cached, text-only, every mode
allowed.

- A provider with `capabilities.external_web_access = false` falls back from live and indexed
  search to cached search.
- Amazon Bedrock searches only through Mantle, and only cached: Bedrock Runtime declares no search,
  and requirements that allow only live or indexed search leave Mantle without one.
- A turn whose catalog model declares `web_search_tool_type = "text_and_image"` asks for text and
  image results; a model without a catalog entry keeps the host's result kind.
- Product requirements and provider capabilities only narrow the modes a host permits with
  `CodingHost::with_web_search`. An explicit host disable remains in effect. Configured tool options
  take precedence field by field. A host that selected `with_web_access` still has no native search.
- Threads with an injected model resolver use the host's provider capabilities and result kind.
  Product search modes, requirements and tool options still apply.

Models marked `use_responses_lite` keep receiving hosted search. For image-capable catalog entries
this now adds `search_content_types` to the tool and `web_search_call.results` to the request's
`include` list. Codex omits hosted tools on Lite requests. The Lite transport is pending.

### Continuation input after in-run compaction

`RunResult::continuation_input` and automatic checkpoint resume now omit generated records
covered by a run's compaction summaries, including superseded summaries.

Both `PreserveAll` and `Normalized` use the model-visible history so a continuation respects
handoff and compaction boundaries. `PreserveAll` skips normalization. The OpenAI Agents SDK's
`to_input_list(mode="preserve_all")` exposes the full converted history, including records outside
the handoff projection. In rusty-agent, the full record view is available through
`RunResult::new_items` for the segment and `RunState::generated_items` for the entire run.

### Spawned agents are threads of their own

A coding thread's spawned agents now behave as Codex's spawned threads: each has a rollout, hooks,
an MCP identity and a managed network proxy of its own. What changes for hosts and hook authors:

- **Rollouts.** The app server records every agent a persistent thread spawns into the server's
  store, with Codex's `ThreadSpawn` metadata (root and parent session, depth, path, agent type). An
  ephemeral thread's agents record nothing. `AgentControl::with_root_session_id` names the root's
  session without a store; `with_rollout_store` now requires the same session if one was named.
  `with_root_lineage` lets a spawned thread resumed on its own continue its spawn lineage.
- **Hook identity.** A spawned agent's hooks report its own `session_id` and transcript, and
  `PreToolUse`, `PostToolUse`, `PermissionRequest` (network approvals included), `PreCompact`,
  `PostCompact` and `UserPromptSubmit` carry `agent_id` (the agent's session) and `agent_type` (the
  type the spawn asked for, or `default`). Hook MCP calls carry the agent's thread in
  `_meta.threadId`, and `hook/started` and `hook/completed` name the agent's thread as `threadId`.
- **Lifecycle hooks follow the thread's identity, not `parent_run_id`.** A spawned agent — live, or a
  spawned thread resumed with `thread/resume` — runs `SubagentStart` once (on its first run) instead
  of `SessionStart`, ends each turn with `SubagentStop` (parent transcript in `transcript_path`, its
  own in `agent_transcript_path`), and runs no `SessionStart` (of any source, compaction included),
  `Interrupt` or `SessionEnd`. Agent-as-tool runs inside a thread keep their previous behavior.
- **Network.** Each thread a `CodingThreadFactory` prepares, and each spawned agent, has its own
  managed network proxy and approval service, so `ApprovedForSession` and saved rules take effect
  only in the session that made them until another session rebuilds its proxy. Threads from the same
  factory no longer share one proxy. A spawned agent's network approvals reach the client over its
  parent thread's connections with the agent's thread and run, and are withdrawn when that run ends.
- **`thread/list`.** Spawned threads are left out unless asked for: with no `sourceKinds` and no
  relation filter, and with `sourceKinds: []` whatever else is given. `parentThreadId` or
  `ancestorThreadId` without `sourceKinds` still list them.
- **Session state.** A spawned agent's command, patch and MCP approvals and its permission grants
  are its own: an "allow for this session" in the parent does not carry over to it, nor the reverse.
  Its permission requests reach the client as its own, like its network approvals.
- **Archive, delete and unload** share one close per loaded thread: the thread shuts down (its
  `SessionEnd` hooks first), then its tree's agents and pending spawns are let go of, then its
  rollout. A thread leaves the server only once all of that succeeded; otherwise it stays loaded
  and the next unload, archive or delete continues the close; an unload that outlasts its timeout
  keeps waiting for it, and `thread/resume` of such a thread finishes the close and loads it again
  from the store, or fails if it cannot. Archive and delete close every
  running thread of the subtree before touching storage and fail without changing anything if one
  cannot be closed. A thread being removed cannot be resumed until it is.
- **`AgentControl`** gains `stop_spawning` (refuse spawns and runs without stopping anything),
  `shutdown_report`, `settle_spawns` (wait for spawns a shutdown did not wait for) and
  `inject_context` (add context to a spawned agent's run — while it waits for approval, to the
  run it continues as, leaving the checkpoint the host holds unchanged, and to its history if it
  is cancelled instead, or the continued run fails before delivering it — or, recorded at once, to
  its history while it is idle). `settle_spawns` also reports, as closed, the spawns
  `stop_spawning` returned that have cleaned up since. A spawned agent's pending client requests
  are withdrawn, with `serverRequest/resolved`, when the run that asked ends, even if the tool
  waiting for them was cancelled, and are sent again to a client that resumes the parent thread
  while they wait; one raised while a client resumes the parent is sent to the connections
  subscribed once it is kept, so it reaches that client either way.
- **`thread/resume` with other settings.** When the resume closes the idle loaded thread to reload
  it and that close fails or times out, the resume now fails (retry it) instead of rejoining the
  shut-down thread; Codex rejoins there. A resume that meets a close still in progress waits for it
  as long (ten seconds) and fails the same way, so a stuck close does not hold up other threads.
- **Soft wall-clock stops deliver queued context.** A run that ends `BudgetExhausted` on its wall
  clock now delivers the context its hook context queue holds into its history, as a completed run
  does; before, a thread's run sealed the queue with nobody to read it, and a run without an owner
  left the entries in its result's pending context. A spawned agent's run that fails or is
  cancelled leaves its undelivered context in the queue for the tree, as a thread's run does.
- **Recorders.** `RolloutRecorder::shutdown_materialized` closes a rollout the way Codex closes a
  spawned thread (materialize, flush, shut down). A recorder that wraps another must forward it.
- **Factories.** `SpawnedAgentRequest` gains `session_id`, `parent_session_id` and `forked`;
  `PreparedSpawnedAgent::with_run_config` adjusts the agent's run configuration;
  `SpawnedAgentResources` gains `rollout_created` and `run_ended`. A spawn now reserves its path
  before the factory runs, and a cancelled or refused spawn releases what the factory gave it.

### Automatic compaction covers a thread's whole history

An `AgentThread` whose run configuration installs the compaction capability now compacts its whole
history the way Codex does. The check runs before a turn records its prompt, and again between two
steps of a turn that needs a follow-up. It reads the provider's last reported total plus an estimate
of what was recorded after it. When the policy's limit is reached, everything is replaced with the
retained user messages and a summary, and a `compacted` rollout entry is written. Before, only
the records of the running turn were measured and projected, so a thread of many short turns never
compacted.

- **A thread's run no longer produces an in-run `Compaction` record** from the compaction
  capability. A run can now install a compacted history as its model-input base mid-turn. New
  `RunState::compacted_history` and `RunState::has_model_input_base` report that, and
  `RunState::handoff_projection` returns `None` while a compaction's base is in force.
  `RunResult::continuation_input` continues from the replacement. Code that read
  `handoff_projection().is_some()` to decide whether `model_input_base` differs from the opening
  input should call `has_model_input_base()`.
- **A thread's automatic compaction fails the turn when no summary can be obtained**, and keeps the
  prompt, as Codex does. Before the prompt is recorded, the turn ends `failed` without sampling.
  Between steps, the run fails. The summary request is retried under the run's retry policy, and a
  request whose input overflows the window is resent without its oldest item; a summary cut off
  at its output limit ends the attempt. A mid-turn summary is charged to the run's usage and
  budget, and a run whose token budget the summary spends ends before sampling again. Runs without a thread keep the previous behaviour: they continue uncompacted.
- **`ContextProcessorRequest::with_session_history` and `with_reported_tokens`** let a host mark a
  request's history as a whole session's and pass the provider's reported total. A processor that
  ignores them behaves as before.
- **The coding host's compaction capability triggers at 90% of the model's window**, Codex's
  `auto_compact_token_limit`, measured against the reported total. The framework default stays at
  60% of an item-only estimate.
- **A rebuilt thread restores the reported total** (`RolloutReconstruction::reported_tokens`,
  `AgentThreadBuilder::with_reported_tokens`), so a thread resumed over the limit compacts before
  its first turn. Only the run's own sampling usage is restored: it is now marked
  (`RolloutModelUsage::with_sampling`), while summary requests and agent-tool runs keep billing
  the run unmarked. A sampling that reported no usage clears the total, as it does in the live
  thread. Usage records written before this change carry no mark and restore no total.
- **A turn that compacts before its prompt records its start first**, as Codex persists
  `TurnStarted`: a `run_started` record with no input, then the compaction, then the turn's start
  again with its prompt. Cuts at a turn boundary therefore leave the compaction with its turn,
  also while it is still running. `truncate_rollout_before_nth_user_message` still cuts at the
  message itself, as Codex does, so a compaction its turn wrote ahead of it stays in the cut.
- **Replay numbers only the input it shows.** A turn's prompt is replayed as
  `turn_input_item_id(turn, 0)` even when hook context (for example a `SessionStart`
  `additionalContext`) was recorded ahead of it in the same start, matching the id the live thread
  reported. Hidden context messages no longer take a number.
- **A response stopped at its output token limit reports `provider.output_limit`**
  (`ProviderErrorKind::OutputLimit`) instead of `provider.context_overflow`. This covers OpenAI
  Responses `incomplete/max_output_tokens`, Chat Completions `finish_reason: length` and Anthropic
  `stop_reason: max_tokens`. `provider.context_overflow` now means only that the input exceeded the
  window. Code that matched `ContextOverflow` to detect a truncated answer should match
  `OutputLimit`. Recoverability is unchanged (`RetryableWithChange`).
- **`RunConfig::with_compaction_retry`** supplies retries for a thread's compaction summary
  request when the model settings configure none. The coding host installs Codex's five.

### Manual compaction in thread rollouts

`thread/compact/start` records a `compacted` rollout entry containing the model-visible
replacement history. Existing rollouts replay as before. Upgrade readers before resuming or
forking a manually compacted rollout. Older readers skip the new entry and reconstruct from the
original transcript, so they can send pre-compaction history to the model again.

### `on_tool_end` carries the answer a call settled into

`LifecycleHook::on_tool_end` now fires where the reference raises it: after the call's result is
final, with that result. A failure has been answered by the tool's failure policy (the generic
failure object, the tool's `handle_failure` text, or the timeout message), PostToolUse and the
output guardrails have run and a refusal has replaced what they refused, and the output has been
committed and its custom data extracted. Before, it fired right after the invocation, before any of
that, with the tool's own `Result`.

- **`ToolEndInput::output()` returns `&ToolCallOutput`**, the answer the model is shown and history
  records — including the kind of call it answers (a custom call's answer is a custom one) and the
  custom data extracted for it — instead of `Result<&ToolOutput, &Error>`. A tool's own output is read back with
  `ToolOutput::from_stored(input.output().output())`; a framework-rendered failure is the
  `{"error": {"code", "tool"}}` object. **A hook that matched on `Ok`/`Err` must be rewritten**:
  `failure_code()` still tells a failure from a result, and now also names failures the tool worded
  itself, output guardrail refusals (`guardrail.tool_output`), PostToolUse denials and in-call
  approval refusals.
- **`ToolEndInput::new(call, output)` takes `&ToolCallOutput`**; `with_failure_code(code)` marks a
  failure. Code that only implements `on_tool_end` does not construct it.
- **A call that leaves as an error raises only `on_tool_start`.** A failure the policy propagates
  (`ToolFailureHandling::Propagate`, a `Custom` handler that declines), a timeout under
  `ToolTimeoutBehavior::Propagate`, an output guardrail that raises, and a failing custom-data
  extractor no longer raise `on_tool_end`. A cancellation of the call's scope (the run's, or a
  failing sibling's teardown) and calls waiting on an approval raise none, as before. A host that
  paired every start with an end must allow for unpaired starts on failed runs.
- **A refusal of a started call ends it with that refusal.** A permission hook or the host
  rejecting an approval the tool asked for from inside its invocation, or the current policy
  denying its continuation, ends the call with the rejection message the model is shown
  (`hook.permission_request` or `tool.permission_denied`) rather than with a `PermissionDenied`
  error.
- **An end that fails no longer re-runs the tool.** The output is committed before `on_tool_end`
  runs, so a run that fails in the callback resumes from the committed output, as it already did
  for a failing custom-data extractor. The committed output now carries the custom data the
  extractor added, so the resumed run has it without running the extractor again.

Two failure paths change with it, so that every answer settles the same way:

- **A model-visible failure from a started call is checked, committed and extracted.** Under
  `ToolFailureHandling::ModelVisible` the `{"error": {"code", "tool"}}` object the model is shown is
  now given to the tool's output guardrails, committed, and handed to the custom-data extractor,
  as the reference sends its default failure message through all three. Guardrails and the
  extractor see the object as text (`ToolOutput::text` of its JSON), and a guardrail refusal
  replaces it; what the model is shown otherwise is unchanged. A custom tool's failure text, which
  was already checked, is now committed and extracted too. An approved call that fails this way and
  then fails in `on_tool_end` resumes from its committed answer instead of running again.
- **A cancellation an invoked tool reports itself is its own failure.** A tool (or an agent tool's stream
  handler, which stops the nested run) that returns `Error::Cancelled` while its call's scope is
  still live is answered by its failure policy like any other failure — the failure object with code
  `cancelled`, its `handle_failure` text, or propagation under `Propagate` — and the run continues,
  as the reference hands a tool's own `CancelledError` to the failure function. Before, it always
  stopped the run. A cancellation of the call's scope still stops the run without asking the policy.

Typed function arguments are now decoded inside the admitted invocation, after permission,
approval, input guardrails, and `on_tool_start`. If decoding fails, the tool body is skipped.
The failure policy and output settlement run as they do for other invocation failures. An error
that propagates emits only `on_tool_start`.

For generated function tools, dynamic approval evaluates the original arguments when they can
bind unchanged without running application code. Omitted fields, including those with defaults,
and values that change on binding require explicit approval. An explicitly supplied defaulted
field is checked like any other field. The approval question carries the original arguments
without tool-prepared state when inspection cannot proceed. Handwritten tools, including typed
agent tools and sandbox capabilities, continue to give their approval callbacks the parsed
arguments. Fixed permission decisions still take precedence.

### Namespaced tools are hooked under Codex's flat names

Product hooks name a namespaced function tool as Codex's `flat_tool_name` does. In Codex's
default namespace (none, an empty one, or `functions`) the name is the bare tool name; in any
other namespace it is the namespace and the name joined with nothing between them. Both kinds
change from the dotted name used before:

- `functions.echo` is now `echo`.
- `collaboration.spawn_agent` is now `collaborationspawn_agent`, and the other collaboration
  tools likewise; a namespaced dynamic tool changes the same way (`crm.lookup` is `crmlookup`).

MCP tools keep their `mcp__server__tool` names, and tools without a namespace keep their names.
**A hook matcher written for a dotted name must be rewritten.** Matchers are regular expressions:
the regex `^collaboration\.spawn_agent$` becomes `^collaborationspawn_agent$`, and
`^functions\.echo$` becomes `^echo$`. In a TOML basic string the backslash is itself escaped
(`matcher = "^collaboration\\.spawn_agent$"`); a literal string keeps it single
(`matcher = '^collaboration\.spawn_agent$'`). As in Codex, `spawn_agent` has the `Agent` matcher
alias in the default namespace (which now includes `functions`) and in `multi_agent_v1`, and none
in `collaboration`. `ToolOrigin::qualified_name` is unchanged.

### Typed tool inputs accept what their type defaults, whatever strictness advertises

`FuncSchema::for_input`, and with it `ToolInput::func_schema` and every tool built on a
`#[derive(ToolInput)]` type, now checks a call against the type's own derived schema rather than
the strict schema it advertises. What it advertises is still `ToolInput::tool_schema`, including a
declaration the type supplies itself. This is the split Python's `function_schema` makes, and the one
`#[tool]` functions already had: strictness shapes what the model is shown, and the input type
decides what a call may send.

- **Omitted fields.** A call may leave out a field Serde defaults (`Option<T>`, `#[serde(default)]`)
  even though strict advertising lists every property as required. Such calls were refused with
  ``required argument `$.<field>` is missing``; they now decode to the default. Built-in tools
  with optional arguments, such as `read_file`, `grep` and `glob`, are affected. **A tool that
  relied on strictness to require an `Option` field** must make the field non-optional or check
  it in the tool.
- **Unknown arguments.** They are refused only when the type uses `#[serde(deny_unknown_fields)]`,
  as every strictly advertised built-in input does; otherwise they are ignored, as Serde ignores
  them. Nested types keep their own policy. Previously strict advertising refused them at every
  level.
- **Opaque fields.** A `serde_json::Value` field, which schemars describes as JSON Schema's
  `true`, accepts any value; the argument check used to fail on such a node.
- **Unchanged.** The advertised schema, its hash and `TOOL_SCHEMA_REVISION`; fields Serde requires
  stay required, and a present value is still checked against its type.
- **`exec_command` with policy resolvers** decodes every call with Codex's full argument set,
  whichever form it advertises. It checks `additional_permissions` as Codex parses it, accepting
  the canonical `file_system.entries` form as well as the advertised `read`/`write` one and
  refusing anything else before a host policy runs; the value reaches the policy as sent. With additional permissions off, `sandbox_permissions:
  "with_additional_permissions"` or `additional_permissions` in either form is no longer an
  argument error; it reaches the policy, which refuses it as Codex does. With them on, the
  canonical form is no longer refused before the policy reads it.

### Tool arguments that are not JSON are answered instead of failing the response

A function call whose argument text is not JSON no longer fails the model response that carried
it. As the reference SDK parses arguments only when it invokes the tool, the call is recorded
with its text and answered as a failure when it runs; the run continues.

- **Recorded calls.** The OpenAI Responses and Chat Completions adapters, buffered and streamed,
  turn such text into `ToolCall::unparsed(call_id, name, text)`: `arguments()` is `null` and the
  new `unparsed_arguments()` returns the text. A handoff called this way becomes a `HandoffCall`
  with `with_unparsed_arguments(text)`. Blank text still reads as `{}` and `"null"` as `null`;
  only text that does not parse is affected. **A host that reads `ToolCall::arguments()`
  directly must check `unparsed_arguments()`**: a `null` there may be text that was not JSON.
- **Replay.** Both OpenAI adapters send the text back exactly as the model wrote it. Anthropic,
  whose `tool_use.input` must be an object, receives `{}` for such a call; its paired
  `tool_result` carries `is_error: true`. Anthropic also receives `{}` for a tool or handoff call
  whose arguments are JSON but not an object (`null`, an array, a string, a number), which were
  sent as they were and refused by the API; the call in history keeps its arguments.
- **Dispatch, by default.** The call keeps the framework's approval semantics. PreToolUse runs and
  sees the text as a JSON string, with `ToolHookData::has_unparsed_arguments()` set. A tool that
  would ask (`Always`, `Dynamic`, or a fixed `ask` rule) is asked about without calling its
  `needs_approval` or `approval_state`, which cannot read the text; the PermissionRequest hook sees
  the text and the mark. A fixed `deny` still refuses first, and with prompts off a question is
  still a refusal. Once admitted, the input guardrails run on the text
  (`ToolInputGuardrailData::has_unparsed_arguments()`), and a guardrail refusal is the answer.
  Otherwise the tool's failure policy answers with an `InvalidInput` error whose source is
  `ToolArgumentDecodeError::InvalidJson`: `ModelVisible` gives the generic failure object,
  `Custom` calls the tool's `handle_failure`, and `Propagate` fails the run. A rejected approval
  is answered by the rejection alone. The tool's `decode_input` and `call` never run, and
  PostToolUse does not fire.
- **Lifecycle.** As the reference parses arguments inside the invocation, an admitted call is
  narrated as an invocation that started and failed: `on_tool_start` fires once the input
  guardrails allow it, with `ToolStartInput::has_unparsed_arguments()` set. `on_tool_end` follows
  with the answer the failure policy gives, under the `tool.invalid_input` code; when the policy
  raises, only the start fires (see "`on_tool_end` carries the answer a call settled into").
- **Repeat detection.** The repeat breaker fingerprints such text apart from every parsed value:
  a model that corrects the text into a real `null`, or into the same characters as a JSON
  string, has changed its call; the same text sent again is a repeat.
- **Every answer is an error.** The output of such a call is marked `is_error: true` however it
  was worded, including a tool's own `handle_failure` text, and the mark is set before the output
  is committed, so a run resumed after a failing custom-data extractor sees the same flag.
- **Rewrites.** A PreToolUse hook that rewrites the input into JSON sends the call down the
  ordinary path with the rewritten arguments; an approval asked after the rewrite holds only the
  rewritten value.
- **Approvals across a checkpoint.** A `ToolApproval` for such a call keeps the text
  (`ToolApproval::with_unparsed_arguments`, `unparsed_arguments()`), so the approved call resumes
  as the call that was asked about.
- **Handoffs.** `HandoffInvocationHandler` has a new defaulted method, `consumes_arguments`
  (`true` by default). The runtime now invokes handoffs through the new
  `HandoffSpec::invoke_call(context, call)`. For a handoff whose text was not JSON, a handler that
  reads its payload — a typed `with_input_type` handler, or a custom handler that keeps the
  default — is not called and the run fails with `provider.behavior` (`invalid handoff input`),
  as the reference raises `ModelBehaviorError`. A handoff without a handler transfers as usual,
  and a `with_on_handoff_fn` callback runs and the handoff transfers. A custom handler that
  ignores its payload should return `false` from `consumes_arguments` to keep transferring.
- **Streaming.** A call started early from the stream and the terminal response must also agree
  on the unparsed text: swapping such text for the equal JSON string, or for `null`, fails the
  turn with `provider.behavior` like any other changed streamed call.
- **Tools.** The `ra-tools` entries with their own argument-error wording report such a call in
  that wording: `exec_command`, `write_stdin`, `grep`, `glob`, `read_file`, `view_image`, the
  `memory` and `web` entries and `skill` give `Invalid arguments: arguments are not valid JSON:
  … .` with their usual guidance, and `apply_patch` gives `apply_patch verification failed:
  invalid arguments: arguments are not valid JSON: …`. The tools ported from Codex handlers give
  Codex's text: the collaboration tools, the MCP resource tools, `request_permissions`,
  `update_plan` and `request_user_input` give `failed to parse function arguments: …`, after
  `update_plan`'s Plan-mode refusal and `request_user_input`'s root-thread and mode refusals as in
  Codex; the skills namespace tools give the parser's diagnostic alone.
- **Anthropic streams too.** In a streamed response the adapter accepts (`stop_reason`
  `tool_use`, `end_turn`, `stop_sequence` or none), malformed JSON assembled from
  `input_json_delta` fragments becomes a `ToolCall::unparsed` or a `HandoffCall` with
  `with_unparsed_arguments`, as above. Replay sends the call with `input: {}`. Empty or
  whitespace-only input keeps the initial `{}`. A response stopped at `max_tokens` still
  returns `provider.context_overflow`.

#### Coding product: reported before any approval

The coding host turns on the new `RunConfig::with_unparsed_arguments_reported_before_approval`
(also on `PermissionEngine`, read with `reports_unparsed_arguments_before_approval`), as Codex's
handlers answer arguments they cannot parse before any approval. Such a call is then asked about
by nobody — no PermissionRequest hook, no client approval request — while a `deny` rule or an
action-class restriction still refuses it before PreToolUse. A question that prompts being off
would have turned into a refusal (an `ask` rule, or a tool that asks) is skipped like any other,
so the call is answered with its argument error rather than `tool.permission_denied`. This is a product choice; the option is off by default and SDK hosts
keep the framework semantics above.

Product hooks follow Codex's payloads. An ordinary function tool or MCP tool's PreToolUse receives
the text as a string as its `tool_input`, and a rewrite into an object reaches the tool or MCP
server as given. `exec_command` and `apply_patch` run no PreToolUse for such a call, even when
the text reads as a patch. The hook bridge now recognises the patch tool by the selected tool
rather than by its name, so a host function or dynamic tool that happens to be named
`apply_patch` is hooked as the ordinary function it is: its own name without the `Write`/`Edit`
aliases, its arguments as input, and rewrites handed back unchanged.

#### Checkpoints and older builds

`RUN_STATE_SCHEMA_VERSION` is now 20. Tool calls, handoff calls and approvals persist the text in
a new `unparsed_arguments` field; records without it read as before, and a build that does not
know it keeps it and writes it back unchanged. History that holds such calls stays readable and
writable by 0.3.0, though 0.3.0 replays the call with `"null"` (Responses) or `"{}"` (Chat)
arguments.

A checkpoint still **waiting** on such a call is written so that 0.3.0 refuses it before calling
anything, rather than handing the tool or handoff handler `null`:

- An approval of such a call keeps its routing key in `unparsed_call_lookup_key` instead of
  `lookup_key`. 0.3.0 refuses to approve it, or to resume one approved by a newer build, because
  it lacks a routing identity. 0.3.0 can still reject it; the rejection runs no tool, but that
  call's result is then missing from the tool results `tool_use_behavior` sees.
- A pending handoff stores such a call with its text as the argument while the history keeps
  `null`, so 0.3.0 refuses to load the checkpoint (`pending handoff call has no stored record`),
  history included.

These guards are needed because a `RunState` from a newer schema is still read rather than
refused: unlike the reference SDK, which rejects a newer or unsupported schema version outright,
this crate keeps unknown fields and continues. Let this build finish the turn that holds such a
call before handing its checkpoint to an older one.

### `apply_patch` applies and writes as Codex does

`ra_tools::apply_patch::ApplyPatchTool` now applies updates with Codex's matching and commits
files in Codex's order. Patches that used to be refused now apply, and a few results differ:

- **Matching.** Each `@@` section applies at its first match; repeated context is no longer refused
  as ambiguous. A section is matched as one contiguous block even where context follows a change
  inside it. A chunk that only adds lines appends them to the end of the file instead of inserting
  them at the search position. A `@@` scope line must match a whole line at one of the usual
  tolerance levels; the trimmed-prefix fallback is gone. A lone CR is a line ending, and an updated
  file always ends with a line ending.
- **Overwrites.** An added file overwrites a file already at its path, and a moved file overwrites
  its destination, instead of failing with `FileAlreadyExists` or `DestinationAlreadyExists`. A
  directory is never replaced.
- **Moves.** A move writes its destination first and removes the source afterwards. A destination
  that cannot be written leaves the source untouched; a source that cannot be removed leaves the
  destination written and is reported as a partial application naming only the destination. A
  move without changes is written anew at its destination rather than renamed, so other hard links
  to the source keep its contents. A move onto its own path follows the same write-then-delete
  sequence as Codex and removes the file.
- **Isolation is unchanged.** Every write replaces the directory entry with a fresh inode, a
  symbolic link at the target is replaced rather than written through, and an overwritten file
  keeps its permissions.
- **Records.** An overwrite is recorded as `FileChangeKind::Updated`, and a move with changes as a
  single `Moved` change carrying its line counts (it used to be an `Updated` change followed by a
  `Moved` one). If removing a move's source fails, only the destination write is recorded, with
  the full written line count and no source-line removals, as for an Add or overwrite.

`ra_patch::apply_chunks` is the new applier; `ra_patch::apply_hunks` keeps its stricter behaviour
for callers who want ambiguous context refused. A `PatchHunk` that continues the `@@` section of
the one before it now serializes `continues_previous: true`; records without the field read as
before. `RootedFileSystem::write_file_nofollow` is the new write primitive behind overwrites.

### Permission hooks see the prepared approval before the call too

A PermissionRequest hook asked before a call now receives the state the tool prepared for that
question, as one asked from inside the call already did: `ToolHookData::approval_state()` returns
what `Tool::approval_state` returned, and `None` when the tool kept nothing (for example a call a
fixed `ask` rule puts to the hooks that the tool would not have asked about). Hooks that treated a
before-call state as impossible should read it as the tool's own description of the question.

The coding product's `write_stdin` permission request now gives hooks Codex's input:
`{session_id, chars, parent_call_id, approval_id, environment_id, cwd, tty,
sandbox_permissions, additional_permissions}`, with `cwd` as a `file:` URI. `session_id` is this
build's string session ID and `tty` is always `false`; `parent_call_id` and `cwd` are `null` for a
terminal that recorded no launching call or no absolute launch directory. The local wait
parameters (`until`, `match_text`, `control`, `yield_time_ms`) are no longer part of the hook
input. When the input was not reviewed into an approval — a fixed `ask` rule over input the
review would not ask about, or another stdin policy's state — hooks receive the call's
arguments as before.

### `apply_patch` verifies before it is asked about, and approvals are prepared before hooks

A patch is now verified against the workspace before anybody is asked about it or anything is
written, as Codex's patch handler does, and its file-change item follows the tool's own begin and
end events.

- **Verification first.** A patch that cannot be parsed fails at decoding, before any hook; one
  whose files do not check out (a missing file to update or delete, context that is not found, two
  operations on one path) fails with `apply_patch verification failed: …` without asking and
  without writing anything. A later operation that cannot apply no longer leaves earlier ones
  written: the whole patch fails at verification.
- **Failures are errors.** `ApplyPatchTool::call` returns `Err` for every failure — verification,
  a policy refusal, and a patch that stopped part way — and `Tool::handle_failure` renders the text
  the model reads (the tool now selects `ToolFailureHandling::Custom`). Hosts calling the tool
  directly receive the error instead of an `Ok` text; post-tool hooks no longer see failed patches
  as results.
- **Policy refusals reach the model.** An approval resolver installed with
  `with_approval_resolver` refuses a patch by returning `ra_tools::exec_command::rejection(reason)`;
  the reason is the model's text, given once the patch has been verified. `needs_approval` answers
  `false` for such a refusal instead of propagating it. Any other resolver error is still the
  host's error. The coding product's patch policy now refuses this way, so `apply_patch is denied
  by the read-only sandbox policy` and `patch rejected: …` are model-visible results rather than
  run failures.
- **Without a resolver** the tool still always asks, and an invalid patch is now reported without
  an approval interruption.
- **Events.** `FileEvent` has two new variants, `PatchApplyBegin(PatchApplyBeginEvent)` and
  `PatchApplyEnd(PatchApplyEndEvent)` (with `PatchFileChange` and `PatchApplyStatus`), Codex's
  `PatchApplyBegin`/`PatchApplyEnd`. A begin is emitted once per call, after verification and
  before the question or the write; an end follows every announced patch. A match on `FileEvent`
  needs an arm for them (the enum was already `#[non_exhaustive]`).
- **Approval preparation.** For every call the permission stage asks about — a tool's own
  `needs_approval`, a fixed `ask` rule, or an `Always` policy — the runtime now calls
  `Tool::approval_state` before the PermissionRequest hooks, and a hook's approval hands that state
  to the call (`ToolResume::before_call`) as a host approval does. An `InvalidInput` error from
  `approval_state` ends the call as its failure without asking anybody. For `exec_command` this
  means a hook-approved command runs as approved: an escalation applies at once and a sandbox
  retry is not asked about again, as in Codex.
  A typed `exec_command::rejection(...)` from command-policy approval preparation is rendered
  as the command's failure before any permission hook or host is asked, including under a fixed
  `ask` rule. Its reason is preserved verbatim. At this boundary the tool classifies that refusal
  as `InvalidInput` to use the runtime's existing pre-approval failure handling; invocation-time
  refusals remain `PermissionDenied`, and other policy errors keep their classification.
- **Hook answers are recorded.** A PermissionRequest hook that allows or denies now records an
  `ApprovalEvent` (`Approved` / `Declined`) for the call, once per question, as the host's answer
  is recorded. A command a hook refuses therefore ends `declined` rather than `failed`.
- **Items.** `ThreadToolItems` has a new defaulted method, `unfinished`, which ends an
  event-driven item still in progress when its call's result arrives. An item that has ended is no
  longer changed by a later event for its call. A file change left in progress by an interrupted
  turn no longer keeps that turn in memory. The coding host's file-change items are now driven by
  the patch events: a patch that fails verification or is refused by its policy shows no item, and
  one that is asked about shows its item before the question.
- **Hooks.** The coding product does not run PreToolUse for an `apply_patch` call whose patch
  cannot be parsed.

### macOS command sandboxing through canonical permission profiles

On macOS, coding shell commands — including background terminals, their stdin, approved
escalations and sandbox retries — now run under Seatbelt with the thread's canonical permission
profile, through the same sandbox manager and profile builder as the filesystem helper. Behaviour
visible to users and hosts:

- Under the default `:workspace` profile, `.git`, `.agents`, `.codex`, `.rusty-agent` and `.aws` in
  a writable root are read-only to commands, including creating them for the first time; a command
  that must write there, such as `git commit`, needs an approved escalation.
- Deny-read paths and globs from permission profiles and requirements are enforced for commands.
  An approved escalation broadens writes only and keeps every denied read; a command allow rule no
  longer runs such a command outside the sandbox.
- A running terminal whose denied-read restrictions changed is refused further input and must be
  restarted under the current policy.
- `seatbelt_network_policy.sbpl` returns, in the shared Seatbelt directory, as the network section
  of command profiles with network enabled; the filesystem helper still uses no network section.
- Linux and Windows now retain canonical command profiles too. Before invoking a legacy backend,
  execution rejects denied reads, read-only carveouts, protected metadata (including paths not yet
  created), and any profile that cannot be represented by the backend's root lists. There is no
  automatic fallback to flattened roots or unsandboxed execution. In particular, the default
  `:workspace` profile is refused on these platforms until an enforcing backend is ported. A
  representable read-only profile still requires an available platform backend; Windows currently
  has none. Explicit disabled/external enforcement retains its existing host-owned contract.
- Approved escalation keeps denied reads and is refused on legacy platforms if they cannot be
  enforced. A sandbox that cannot be prepared is reported to the model as Codex reports it,
  `Failed to create unified exec process: <reason>`, classified as an execution failure rather
  than a policy rejection or a lost session.
- The Linux helper and managed network proxy are separate follow-up work.

### Product MCP approval requests and automatic approval

Coding app-server threads now ask the client before product MCP calls execute. The effective
`tool_call_mcp_elicitation` feature selects `mcpServer/elicitation/request` (the upstream default)
or the blocking `item/tool/requestUserInput` fallback. The fallback refuses non-root agent calls
with the upstream parent-agent handoff message. MCP forms report waiting on approval; fallback
questions report waiting on user input. Declines and cancellations skip only the current call;
the model receives the rejection or `user cancelled MCP tool call` result and the turn continues.
Malformed or failed MCP form responses become declines; malformed or failed question responses
cancel only the call. Explicit turn interruption still withdraws the request, and a late answer
cannot approve another turn.

Only Auto can remember a decision for the session. Prompt/Writes downgrade session and persistent
answers to approval of the current invocation. Product approval happens inside the tool through
the existing recoverable interruption contract, so SDK `always_approve` cannot suppress a later
Prompt/Writes question. The generic SDK's approval behavior is unchanged.

The upstream never-policy automatic-approval check uses the effective shared PermissionProfile:
Disabled, External and managed full-disk-write profiles allow the call; restricted profiles refuse
calls that still require approval. Approve mode allows without a product prompt. The coding
adapter lowers its selected legacy policy through the executor's existing profile implementation,
including protected paths; listing a writable root alone does not imply unrestricted authority.

Auto's persistent choice uses the captured project/user/plugin configuration source, falling back
to a session grant if persistence fails. This does not implement the pending general loaded-thread
configuration hot-update capability. Refresh before initial startup now compares the startup
deadline as well as identity, so the first connection uses the newly selected manager budget.

### Streamable HTTP MCP through a configured executor

A thread-owned coding MCP runtime resolves explicit non-local Streamable HTTP registrations
against its executor registry. Set `environment_id` on the MCP server and register that executor
in `environments.toml`. Model tool discovery and calls use the executor's `http/request` RPC,
with response bodies streamed as `http/request/bodyDelta`. The executor dispatches all HTTP
methods for that MCP connection, including SSE and session cleanup.

For bearer credentials, the client sends an environment variable reference on executors that
advertise `httpHeaderEnvVars`. The client checks capabilities for each RPC connection so a
reconnection to an older executor uses the current credential policy. The executor-only policy
requires this capability. Host-owned registrations can resolve a host bearer token for older
executors. Startup HTTP requests carry the remaining MCP startup budget, and the client bounds
the wait for headers and idle body reads. Guardian threads can connect to explicitly configured
remote MCP servers using their inherited environment registry. Remote header helpers and remote
stdio require further support.

This slice supports explicit registrations with a local execution selection. Executor
configuration and selected plugin MCP discovery, remote command selection, and the full
Executor MCP acceptance suite are still pending.

### MCP server-initiated form and URL elicitation

Servers in a thread-owned coding MCP runtime can request input over stdio or Streamable HTTP. The
app server sends `mcpServer/elicitation/request` with the owning thread and server name. It associates
the prompt with the active turn, or sends a null turn ID between turns. Form schemas stay JSON on the app-server wire, including defaults from legacy requests that
omit `mode`. The client answer's action, content, and metadata return to the MCP server. A client
`cancel` answer cancels the interaction while the tool can continue. A server cancellation or
turn interruption withdraws the prompt and emits `serverRequest/resolved`.

The approval policy applies to server prompts. A full-access profile under policy `never`
automatically accepts a standard form with no properties. Interactive standard forms in that
profile require a user thread and a client that declared `openai/standard-form-input`. The
`tool_call_mcp_elicitation` feature selects the UI format for product tool approval.

Waiting for a client answer pauses active request deadlines on the same MCP connection. Legacy
stdio operations can proceed concurrently. Streamable HTTP retains its existing request lock and
stream inactivity timeout. Host-supplied shared runtimes have no single app-server thread owner
and their product registrations do not advertise server elicitation.

The supported `extensions` a client declares in `initialize` (`openai/form`,
`openai/elicitation`, `openai/standard-form-input` and `io.modelcontextprotocol/ui`) are kept, and
the legacy `mcpServerOpenaiFormElicitation: true` adds `openai/form`. Unrelated extensions are
dropped. Only the `form` mode of `openai/elicitation` is kept. As in Codex, the extensions of the
connection that starts, resumes from storage, or forks a thread stay bound to that thread. A
connection that later resumes the loaded thread does not change them. They are advertised in the
`initialize` of the thread's MCP servers, except the client-only `openai/standard-form-input`.
`openai/form` and `openai/elicitation/create` (form mode) server requests are answered only when
their extension was advertised. Otherwise they get "method not found". They reach the client as
`mcpServer/elicitation/request` with mode `openai/form` or `openaiForm`, and their schema passes
through unchanged. Under a full-access profile, only an `openaiForm` request with properties is
surfaced for standard form input. `openai/form` follows the approval policy alone. The advertised
extensions are part of the shared tool-catalog cache key.

`McpClientOptions::with_extensions` sets the advertised extensions. Codex always binds an
elicitation handler; here `openai/form` and `openai/elicitation` are advertised only when
`with_elicitation` binds one, so a client is never offered forms it cannot answer. Only the `form`
mode of `openai/elicitation` is advertised, and the extension is left out when it declares no
`form` mode. `SendElicitation` now receives
an `ra_mcp::client::Elicitation` instead of `ElicitRequestParams`; standard requests arrive as
`Elicitation::Mcp`. `ThreadFactoryRequest::client_mcp_extensions` exposes the loading connection's
`ClientMcpExtensions`.

The `userVerification` mode of Codex's `openai/elicitation` belongs to its host-owned Apps
service and is not ported. Modern `input_required` continuations remain pending.

A strict automatic review request never reaches the client. As in Codex, an active turn with Full
Access accepts a standard form with no fields with empty content and
`_meta.approvals_reviewer = "auto_review"`, before any Guardian configuration check and without a
model call. Full Access means approval policy `never`, no sandbox, and every selected environment
ready: a remote environment still starting under `deferred_executor`, or one that failed to start,
rules it out. Environments have no permission profile of their own here and inherit the thread's.
Product-configured spawned agents open session-owned MCP connections with the inherited client
extensions. Their strict requests use the spawned agent's active run, approval policy, and selected
environments even when the parent has started a turn under a different policy. The spawned
connections participate in product configuration refresh and close with the agent.
A request that arrives between turns is declined, as Codex's reviewer requires an active turn.
Every other strict request receives Codex's strict decline. Codex also declines
outright when Guardian is disabled by config or requirements, when the auto reviewer is not
allowed, and when the request asks for session persistence; its remaining cases run a Guardian
model review, which is not ported, so they are declined here. Codex cancels a request whose turn
is being interrupted; here that turn is no longer active and the request is declined.

### Product MCP policy and connection refresh corrections

The plugin MCP catalog now applies managed plugin requirements before registration, including
per-server command/URL matching and the global empty MCP allowlist. It retains upstream's
requirements-layer emptiness rules: a document containing only empty plugin maps is elided;
empty plugin maps in a retained document deny their servers.

Product MCP registrations now consume `auto`, `prompt`, `writes`, `approve` and per-tool approval
overrides. The SDK's explicitly registered servers retain their original `require_approval`
defaults. A reused healthy connection captures updated deadlines and approval policy for new
model steps; already discovered tools and resource bindings retain their previous policy.
`McpClient::with_binding_options` and `McpToolCatalog::with_binding_options` expose immutable
policy views over shared transport/catalog state. They do not create another cleanup owner or
change transport initialization. `McpServerManagerOptions::connect_timeout()` exposes the configured
deadline for pending-startup reconciliation.

Refresh replaces ordinary failed or closed connections and retains only compatible active
startups. Runtime disables remain disabled. A failed cleanup retains its lifecycle worker so
refresh cannot create a second connection over unconfirmed cleanup. These corrections do not
implement the remaining OAuth, EMA, executor transport or runtime context-injection gaps.

### Reviewed native-process and MCP registration API

The native `ra_exec::process` exports retain Codex's owned Child stdio handles and explicit
ProcessMode choices. MCP catalog provenance, conflict and authority records retain the source
surfaces. Their extension-safety exceptions are scoped to exact files and types, with source
and adaptation reasons in the gate policy. McpCredentialPolicy requires an explicit authority
choice; its added Default implementation was removed and the source Hash derive restored.
Its visibility is public because the catalog and product adapter live in different crates here.

The reviewed API reconciliation contains 52 additions in ra-exec, 70 in ra-mcp, and 462 additions
plus 22 definition/reexport changes in ra-protocol. It accepts the recorded account exclusions
and Rust representation adaptations, including retained protocol-mode labels; it does not claim
support for unimplemented newer MCP lifecycles. Runtime gaps remain tracked separately.
The exact accepted-item inventory has SHA-256
`c87d8c1196b13e59941bd425346b8617f7f22bf33a07e069ddc7abd10e44fb3e`.


### Public featured-plugin metadata and restored wire fields

`plugin/list` again returns `featuredPluginIds` (default `[]`). The fetch trigger retains the
source exact match for `openai-curated`. This product loads the API-key catalog named
`openai-api-curated`, so its lists return `[]` and do not request the featured service.
The ported fetch remains available for the exact-name branch and requests
`/plugins/featured?platform=codex` from the configured service base URL.
The fetch uses the application's route-aware HTTP factory, the source 10-second timeout and a
3-hour success cache keyed by the base URL. Failures log a warning and return `[]` without caching
the failure. `forceRefetch` retains the source featured cache behavior; it does not bypass this cache.
The API-key catalog name is not an alias for this trigger. The source remote-global branch is
not installed.

The source `chatgpt_base_url` key is restored for public metadata, defaulting to
`https://chatgpt.com/backend-api/`. Existing project-layer filtering still prevents repository
configuration from overriding this endpoint. No account authentication, account cookies or remote
plugin mutation services are introduced. Request originator and User-Agent use this product's name.

`PluginSummary` restores nullable `installPolicySource` and `mustShowInstallationInterstitial`;
`PluginDetail` restores nullable `scheduledTasks` and the source schedule value types. The local
converters return `None`, as upstream does. Restoring these protocol records does not install a
scheduled-task execution service or an account workspace policy service.


### Local plugin search

`plugin/search` searches the configured local marketplaces, as Codex's API-key path does. It is
experimental, so a connection must opt into the experimental API. The request reads the
non-project configuration without `cwds` and the latest configuration with them, returns nothing
when the `plugins` feature is off, for a blank term or for any `cursor`, and filters
marketplaces by scope: `global` keeps the built-in marketplaces, `personal` keeps the others and
`workspace` keeps none. Results are ranked as in Codex (exact display name, exact name, prefix,
substring, exact keyword, then any keyword or combined text), de-duplicated by plugin ID or by
name across the curated catalogs, capped at 100, and always report `enabled: false`.

Codex also searches its remote plugin catalog for Codex backend accounts, stitches those results
into the first page and pages through them with `cursor` and `limit`. This product has no such
account, so every response is a single page with `nextCursor: null`, and `limit` is accepted but
not consulted. `ra_protocol::server::protocol` gains `PluginSearchParams`, `PluginSearchScope`,
`PluginSearchResponse`, `PluginSearchResult`, `ClientRequest::PluginSearch` and
`PluginManagementRequest::PluginSearch`.

### Protocol record exceptions and consumer reconciliation access

The plugin/config/hook wire records in `ra_protocol::server::protocol` retain the ported
public-field and enum surfaces. The extension-safety gate now identifies upstream exceptions by
exact source file and type, for both structs and enums; a same-named type in another file does
not inherit an exception. This does not promise Rust source compatibility when upstream adds a
field or enum variant. Wire compatibility and the public API baseline remain separate reviews.

The unreleased product `ConsumerReconcile` now exposes read-only `generation()`, `unavailable()`
and `error()` accessors instead of public fields. Consumer observations keep the same values;
construction remains with the service. The test-only `SerializationAccess` enum is now
`non_exhaustive`.

Policy values are owned by `ra_config` and remain available through their existing public
`ra_protocol::server::protocol` reexports. The underlying definition crate and reflected type
names change. The API reconciliation accepts this owner move while preserving the public reexports,
variant payloads, wire defaults, aliases and custom deserialization. The shared SandboxMode
also gains the upstream configuration value's Default(ReadOnly) implementation and schema derive.
Code depending on reflected `type_name` strings must account for the new definition owner. This review does not close the
remaining product runtime capability gaps.

### Product configuration sources and composition primitives

`ra_config` owns the product source identities, metadata, source display,
`merge_toml_values`, `build_cli_overrides_layer`, shell-filter helpers and `version_for_toml`.
These APIs compose explicitly supplied values. They do not discover files, construct an effective
configuration stack, enforce requirements or configure a running host. Product loading remains
in progress; no configuration file or environment variable is newly read by these primitives.

The product configuration contract follows Codex, independently of `ra_core::config`'s generic
six-source helpers. The latter retain their API, source order, isolation defaults, naming constants
and behavior. Their documentation now describes host-selected generic sources instead of claiming
that the CLI already calls `SourceSelection::all()`. The product will not run values through a
second generic parse/merge/origin pass. The agreed product loader retains `.rusty-agent/config.toml`
for user/project files and does not automatically discover `config.local.toml` or generic `RA_*`
overrides. Dedicated home/platform source adaptation belongs to the actual loader implementation.

`ConfigLayerSource` retains distinct packaged, managed, system, base-user, selected-profile,
project, session and legacy-managed identities. Equality compares identity fields; partial order
compares precedence, so different project files can have equal precedence. Legacy managed layers
remain above session flags. The upstream `dot_codex_folder` field name is retained for API parity;
its value is the selected product project configuration directory.

Composition preserves recursive tables, replacement of ordinary arrays/scalars, canonical aliases,
sparse-overlay preservation of unrelated aliases, structured feature boolean/table compatibility,
credential-source reassignment, host-key normalization and shell-filter representation changes.
It is the ordinary config merge contract; requirements have separate field-specific semantics and
are not implemented by this helper. Session dotted-path writes preserve input order. Fingerprints
retain the exact `sha256:` encoding over recursively sorted JSON, including array order.

`ra-config` enables TOML's `preserve_order` feature as upstream does. Table iteration order is part
of the policy contract: when domain or filter keys normalize to the same key, the later declaration
wins; case-insensitive filter lookup returns the first matching declaration. Using sorted tables
instead can reverse allow/deny or include/exclude decisions even with identical merge code.

The three typed ConfigToml assertions associated with the ported merge fixtures are restored
alongside the schema and explicit product loader. Raw-value merge tests alone do not establish
loader, trust or requirements parity; those paths have separate integration coverage.

### Product MCP and path prerequisites

`ra_config` also owns the upstream MCP server input and transport
model, requirement provenance, sourced values, `Constrained` operations and MCP matching functions.
`ra_config` owns `EnvironmentMcpPolicy` and its complete family of managed MCP identities,
positional/value matchers and plugin requirements, ported from upstream `protocol/src/mcp_policy.rs`.
`ra_protocol::server::protocol` retains its existing public paths as reverse re-exports. This
ownership adapts the upstream lightweight protocol split: this repository's `ra-protocol` includes
app-server/runtime/session dependencies, which must not be pulled into config, MCP or the executor
by these value records. `ra-config` depends internally only on `ra-core` and `ra-paths`; moving
records does not change fields, serde, schema or matching behavior. The public-field records and
closed deserialization unions retain their upstream shape. These are value-level prerequisites: they do not constitute
`ConfigToml`, requirements composition, `ConfigLayerStack`, filesystem source loading,
plugin activation or runtime registration. `config::McpServerConfig` describes a file;
`mcp::McpServerConfig` continues to own an explicitly constructed SDK server registration.

MCP parsing preserves transport-specific errors, local/remote environment variable selectors,
legacy millisecond timeout fallback, positive tool budgets, unknown-field tolerance, OAuth
client secret redaction, startup readiness and credential namespace separation. Exact legacy
command identities continue to ignore arguments; matcher identities match every positional
argument and full URL value. Invalid full-match regexes remain validation errors. The validation
entry point is public in this Internal product crate so explicit callers and the external test
workspace can validate the same raw requirements without fabricating an effective stack.

The OpenAI-account `chatgpt` MCP auth variant is omitted under the repository's account exclusion.
Generic MCP OAuth, enterprise IdP profile/registration values and no-fallback EMA transport checks
are retained. Runtime-only enterprise registration cannot be deserialized from declarations and
is cleared before a failed resolution attempt. Stack provenance selection and enterprise policy
binding are still pending their actual stack consumer; calling the record-construction method is
not evidence that provenance has been checked. OpenAI user/workspace credential custody is not
ported.

`ra_paths` ports the original immutable `PathUri`, `LegacyAppPathString`, platform grammar,
byte-preserving fallback and configuration path validation. Foreign Windows and POSIX text is
preserved until resolution with the owning environment; a foreign URI is refused at native I/O
conversion. These types do not introduce remote filesystem authority. TypeScript export is omitted,
because no TypeScript export consumer is present. The utility has no internal crate dependency,
so Executor consumers need not depend on the coding product. The existing `ra_execpolicy` absolute-path/guard exports remain compatibility
re-exports of this same type. The existing native POSIX permission policy representation
is retained; the new URI module does not claim to upgrade that policy or provide Executor I/O.

The canonical native `ra_paths::AbsolutePathBuf` gains the original explicit-base/checked constructors,
join, parent/ancestor traversal, `Deref<Target = Path>`, owned `PathBuf` conversion and filesystem canonicalization. It owns the synchronous base/home
scope formerly implemented in `permissions::path`; that old public permission guard path remains a
re-export of the same guard, so configuration, manifests and permissions share one scope.
Protocol path adapters also call the shared constructors, including app-server homes and socket
paths; a synchronous home override is honored consistently. Permission adapters retain their
NUL-path rejection while delegating lexical normalization and home expansion to `ra_paths`. The
shared `expand_home_directory` function exposes the existing upstream expansion operation without
forcing relative paths absolute or consulting cwd; this visibility adaptation removes duplicate
implementations in existing consumers.
The guard remains thread-bound (`!Send`/`!Sync`), preserving the existing Rust adaptation for
thread-local state. Base guard drop clears the base as upstream does; home scopes nest and restore
on unwind. Host home fallback uses `dirs::home_dir`, matching upstream. No scope is entered by
default, and relative deserialization without a base still fails.

Both upstream symlink-preserving canonicalization functions now live in `ra_paths`. Existing
skills access uses `canonicalize_preserving_symlinks`; its nested-symlink decision helper is no
longer copied into coding. The permissive function retains logical paths when canonicalization
fails; `canonicalize_existing_preserving_symlinks` propagates those failures. Top-level system
aliases still canonicalize. The earlier claim that these helpers had no consumer was incorrect.

### Executor filesystems, direct environments and selected plugins

Configuration values moved into `ra_config`, preserving their definitions and existing
`ra_coding::config` exports. Environment services now consume the shared owner without depending
on a product crate. No effective product loader or generic source migration is implied.

`ra_filesystem` owns the source `ExecutorFileSystem` contract, read streams, URI permission
profiles, sandbox contexts, environment access keys and ancestor searches. `ra_executor_protocol`
owns the filesystem/discovery RPC records and selected capability roots. These internal records
retain upstream serde fields and defaults; TS and JSON-schema exports are omitted. The earlier
native additional-permission types in `ra_coding::permissions` remain the existing Host grant
representation; they are not the URI executor policy and are not substituted at remote ingress.

`ra_executor` supplies real configured environments, lazy connection ownership, stdio and
WebSocket transports, session resume, bounded RPC, remote filesystem access, metadata request
coalescing, read-stream cleanup, V1 discovery and its environment/sandbox-scoped cache. Successful
and permanent discovery results retain their source cache lifetime; transient failures retry.
Snapshots freeze actual discoveries in selected-root order. Missing environments and failed reads
never fall back to a Host path. `environments.toml` and `CODEX_EXEC_SERVER_URL` retain source
compatibility names. These explicit environment constructors do not install a global manager.

`ra_exec::filesystem::LocalFileSystem::with_runtime_paths` launches a native FS helper for
restricted operations. The new `ra-fs-helper` binary is the configured helper entry point.
`LocalFileSystem::unsandboxed` refuses requests requiring an unavailable helper. macOS uses the
source filesystem-only Seatbelt profile, read/write policy projection, protected metadata/daemon
paths and descriptor handoff. Linux requires a caller-supplied compatible external
`codex-linux-sandbox`; this repository does not ship that binary, and its existing bwrap entry
point does not accept the same CLI. Restricted Linux filesystem operations are unavailable without
that external helper; native launch has not been exercised on Linux. Windows native sandbox
backends remain unported and restricted operations report an error. Foreign Windows/UNC URIs
remain usable through a remote executor and are not interpreted by the orchestrator.

`ra_http` supplies the source route-aware HTTP/WebSocket factory, custom CA handling, destination
policy and system/environment proxy selection. ChatGPT cookie and account backend integration
are excluded. The two native OS proxy modules keep scoped source FFI exceptions; `ra_exec`
retains its separate native-process/descriptor exceptions. No workspace-wide unsafe allowance is
introduced. `ra_tls` owns one copy of the original crypto provider initialization, used by HTTP and
MCP adapters. Docker retains its existing ring-based initialization. Existing best-effort behavior for a preinstalled provider is unchanged.

The workspace continues using crates.io tungstenite. The pinned fork's HTTP CONNECT, SOCKS5,
SOCKS5h and environment proxy algorithms are copied into the WebSocket adapter. Fork-only proxy
URL errors become typed inner I/O errors because crates.io lacks those variants; the unsupported
scheme fallback still recognizes the typed cause. Both original MIT licenses are retained.
Tokio now requires 1.53: native owned-descriptor registration uses its explicit safety contract
instead of the deprecated `AsyncFd::new` API.

`plugins::ExecutorPluginProvider` resolves selected roots through the actual environment-owned
filesystem and retains that exact FS with each `ResolvedExecutorPlugin`. Ownership probes pipeline
up to 256 metadata calls while consuming results in ancestor/manifest priority order. Malformed
ancestor manifests still establish package ownership; discovery and metadata errors remain errors.
Resource descriptors bind every manifest/resource URI to its environment and reject root escapes.
Host and executor parsing share the original URI resolver and URI-keyed manifest cache.

`PluginMcpProvider::load` reads declared/inline/default MCP configuration through the bound FS.
`ra_mcp::plugin_config` ports the Host, executor and portable declaration parsers, including sibling
error isolation, executor cwd containment, remote environment-variable ownership and rejection of
plugin-selected enterprise authentication. `apply_configured_plugin_mcp_server_policies` retains
the selected-plugin restriction formula. Parsing and policy projection do not start MCP servers.

`executor_plugin_hook_sources` consumes discovery snapshots and the supplied enabled-tool catalog.
Only source-allowlisted inline cleanup handlers survive. File-backed hooks remain excluded;
source paths and environment attribution are retained. Browser routing requires the catalog's
connector identity and `_codex_apps.resource_uri`, then routes to the configured local MCP
endpoint with copied trusted metadata. This function admits declarations; execution still belongs
to the Host hook engine. `McpToolInfo::with_connector_id` carries trusted catalog identity with the
existing declaration, without extracting it from untrusted tool metadata.

The environment port is the filesystem-facing direct-transport subset. Process/HTTP execution,
Noise registry/provisioning and refresh, environment-config RPC, V2 discovery, shell snapshots,
and product installation/PATH metadata are not implemented here. Local metadata advertises only
implemented capabilities and reports the source unknown version. OTel metrics and remote span
parent propagation, and observation-only sandbox integrity diagnostics, are omitted; RPC wire trace
fields remain compatible. These omissions do not constitute a complete replacement of Codex's
exec-server. Full product plugin loading, Host contributions and hook dispatch remain separate
unfinished consumers; this change does not mark those tasks complete.

Internal source records retain upstream documentation and field names with file-scoped
`missing_docs` allowances. Specific lint allowances preserve original ownership signatures,
policy tables, native ABI conversions and lifecycle structure; no Clippy group is disabled.

### Host hook configuration and parsing prerequisites

`ra_coding::config` now owns the complete upstream hook declaration types, `HooksToml`,
`HookStateToml` and `ManagedHooksRequirementsToml`. The already committed
`plugins::hook_config` path remains a re-export of those same declaration types. This avoids a
second configuration implementation while preserving callers of the plugin manifest API.

`ra_coding::hooks` ports the original compiled matcher, complete command-output parser and all
output wire records, normalized-identity hashing, trust/enablement predicates and timeout
normalization. Matcher spelling remains part of identity; simple names and pipe alternatives
match exactly, regexes use upstream search semantics, and only occurrence-bearing events retain
matchers. Matcher applicability matches the core enum variants, with a fallback for its
non-exhaustive event set; future unknown event kinds do not acquire matcher behavior. Shutdown
events retain the one-second default/three-second cap, while ordinary events retain 600 seconds
without a new cap.

The parser retains unsupported-field diagnostics, decision precedence, context, legacy forms and
reserved-field behavior. Its output is product data, not an applied SDK permission decision.
Eleven original output-schema fixtures are copied unchanged and compared as JSON values; input
schema records and the upstream schema writer are not included. Upstream descriptions embedded
in those JSON Schemas are retained literally with a local doc-markdown lint allowance. Parser,
matcher and identity operations have Internal product visibility so explicit callers and the
external test workspace can exercise them without a fake effective configuration stack.

Trust hashing requires an already normalized, TOML-representable handler. It does not select a
Windows command, normalize context limits, substitute environment values, discover sources or
establish managed/built-in authority. Those remain discovery responsibilities. The original
managed/built-in precedence and ordinary saved-hash behavior are preserved as separate operations.
The upstream hash panic is reachable with valid JSON declarations: a timeout above `i64::MAX`,
or an additional-context limit above `i64::MAX` on 64-bit targets, cannot serialize as TOML.
Ordinary-event timeout normalization retains these large values. Two panic regression tests
preserve this upstream behavior; any rejection or warning during discovery must be decided and
documented separately when discovery is ported.
`ra_protocol::server::protocol::HookTrustStatus` owns the shared wire metadata; TS/JsonSchema
exports are omitted consistently with other protocol metadata and the Rust enum is non-exhaustive.

This batch does not implement the effective hook-state/config-stack consumer, file discovery,
command/MCP runners, placeholder/environment handling, async process ownership, output spilling or
UserHook dispatch adaptation. Full plugin enablement and configuration prerequisites remain open.
There is no default hook execution or implicit change to SDK lifecycle observers, existing hook
event decisions, tool permissions or sandbox behavior. The workspace's existing regex 1.13.1 is
reused (upstream locks 1.12.3); matcher fixtures verify the ported behavior without changing package
versions or the existing TOML preserve_order setting.

### Explicit plugin configuration values

`ra_config` owns plugin and marketplace configuration values in
`types.rs`, and the shared `AppToolApproval` / `McpServerToolConfig` types in
`mcp_types.rs`. `ra_coding::config` retains compatibility exports of these same types. Plugins consume these product configuration types. Values include optional
activation overrides, `_default`, per-server and per-tool policy, and marketplace origin metadata,
and can be deserialized from explicitly supplied TOML or JSON. This module does
not discover configuration files, resolve layers or requirements, enable installed plugins, or load
skills, MCP servers, apps or hooks. The product configuration loader remains a prerequisite for
those consumers; the existing framework configuration mechanism and source conventions are unchanged.

`PluginsConfigToml::default()` has no `_default` entry. An empty explicit `_default` table enables
plugins by default. `PluginConfig.enabled` remains `Option<bool>`. `allows_plugin` is a policy
predicate: without `_default` it returns true, including for entries with `enabled = false`.
The upstream loader applies `entry.enabled.unwrap_or(true) && policy.allows_plugin(id)`, where
`entry` is the configured plugin entry after layer merging and `policy` is the plugin policy value.
An entry with `enabled = false` remains disabled without `_default` because the first operand is
false. Callers must not use `allows_plugin` alone as a complete activation decision. Configuration
parsing does not validate plugin IDs.

Product `AppToolApproval` retains `auto`, `prompt`, `writes` and `approve`, independently of the
Agents SDK's MCP `require_approval` settings. Its restriction operation preserves the upstream
intersection, including `auto` with `writes` becoming `prompt`. Output budgets remain nonzero and
restriction takes the lower explicit limit without changing approval. These value operations do
not apply either of the upstream installed/selected MCP overlay paths to running servers.

The presence of `ema_auth`, including null or false, retains the unsupported-overlay marker through
serialization. A future loader must consume it as a server denial; parsing alone does not change
`enabled`. No retired authentication implementation is added. The upstream serde and JsonSchema
behavior is preserved: schema restrictions do not add `serde(deny_unknown_fields)` to these types.

### Explicit Git/npm plugin source materialization

`ra_coding::plugins::materialize::materialize_marketplace_plugin_source(&Path, &MarketplacePluginSource)`
ports the synchronous Codex source primitive. Pass a source resolved by the catalog. Local sources
return the same path without existence checks or staging; Git/npm sources return
`MaterializedMarketplacePluginSource`, whose public `path` points into an owned temporary directory.
Keep the result alive through `PluginStore::install`; dropping it removes temporary sources and
retains the original repository and any package already copied into the Store. No install,
enablement or configuration-write operation runs automatically.

Git defaults to Manual mode, retains the upstream safe-bare-repository setting, and disables
terminal prompts. Optional subdirectories use the upstream sparse checkout sequence. SHA takes
precedence over ref; after checkout, `rev-parse HEAD` must match the requested SHA case-insensitively.
Errors preserve status/stdout/stderr and temporary-directory cleanup. The internal Automatic mode
removes exactly the upstream repository-scoped variables, sets `GIT_OPTIONAL_LOCKS=0`, and holds a
trusted bare-repository guard during initial clones. Global Git configuration and transport settings
remain available. Explicit working-directory operations in Manual mode remove inherited `GIT_DIR`.
The trusted staging root is canonicalized and must remain under product home. Its two home-related
diagnostics adapt the upstream Codex branding to `product home`.

npm invokes `pack --ignore-scripts --pack-destination`, optional `--registry`, then `--` and the
package/version selector. It requires exactly one regular `.tgz`, checks its size against 50 MiB,
extracts at most 250 MiB of declared regular-file content, requires `extracted/package`, and checks
`package.json` name equality. Archive extraction retains the source's native-path checks, link and
special-entry rejection, cumulative overflow handling and errors. Extraction can leave prior files
when a later entry fails; the npm owner removes that failed temporary tree. The generic codec's
local pack/unpack implementation is retained internally without account upload or sharing APIs.

This primitive follows the upstream Git/npm transport behavior, including Git environment policy
and archive admission checks. Host installation, marketplace registration/updates, configuration
requirements and runtime refresh remain separate consumers. Completing the product's unified
network-policy task is not a prerequisite for porting plugin materialization or management. That
task's existing OAuth credential-handling and web/MCP policy responsibilities remain unchanged.
Existing upstream HTTP destination, routing and proxy constraints belong
with their HTTP consumers when those are ported. Local Git/fake-npm tests do not validate external
downloads. The source primitive gains no extra network-policy parameter or stricter catalog rules.
Windows background commands retain `CREATE_NO_WINDOW`; the Windows-only console test is ported but
has not run on this host.

### Read-only plugin marketplaces and source descriptors

`ra_coding::plugins::marketplace` adds the Codex catalog list/load/find APIs for explicitly
supplied Host roots and home discovery. Supported layouts, in precedence order, are
`.agents/plugins/marketplace.json`, `.agents/plugins/api_marketplace.json`,
`.claude-plugin/marketplace.json`, and `.cursor-plugin/marketplace.json`. Home precedes selected
roots; catalogs are deduplicated by native path, while distinct catalogs with the same name remain
distinct. A selected root can also be a supported manifest file or a nested directory in a Git
checkout. These functions read local catalogs and manifests without creating a Store or starting
Git, npm, HTTP requests, installation, authentication, or configuration writes.

Local sources resolve against the marketplace root, with the upstream `./` requirement and
Cursor-layout exception. Git/npm sources remain descriptors. Remote fallback manifests expose
metadata only: resource paths and interface assets are removed from parsed listing metadata,
while the generated JSON remains available to a future installer. A selected real local manifest
does not fall back to catalog metadata when parsing fails. Invalid source entries are skipped;
malformed catalog JSON or typed policy fields still fail the catalog. `find_marketplace_plugin`
selects the first resolvable duplicate. `find_installable_marketplace_plugin` then applies
installation and product restrictions without installing anything: missing products are unrestricted,
an explicit empty list rejects selection, and a nonempty list requires a matching explicit product.

The Local/Git marketplace-origin parser and staging admission helpers remain internal, as upstream;
registration and materialization consumers are not included yet. Origin parsing retains its own
reference precedence, local canonicalization, tilde expansion and URL rules; these intentionally
differ from plugin source descriptors. Standalone catalog functions use a disabled manifest cache;
the internal owner-aware list path accepts the existing Store-owned cache for later manager use.
`MarketplaceAddError` retains the upstream public declaration for future public registration
operations and is also returned by the feature-gated test bridge. Its presence does not add a
registration operation to the default build.

`ra_protocol::server::protocol::{PluginInstallPolicy, PluginAuthPolicy, Product}` now carries the
upstream protocol label sets, including their serde spellings and aliases.
Authentication policy is timing metadata only. No account backend or protocol management handlers
are introduced. `ra_coding::skills::SkillProduct` reexports this shared `Product`, preserving its
name, variants, `non_exhaustive` contract and deserialization behavior; serialization, hashing and
upstream Product helpers become available. All three protocol enums use `#[non_exhaustive]` as a
Rust API-evolution adaptation, consistent with other ported protocol labels: downstream matches
must handle future variants. Serde still rejects unknown labels; this attribute adds no wire
fallback. Existing skill filtering and its explicit source selection remain unchanged, and the
extension-safety gate needs no exception. The upstream `JsonSchema` and TypeScript derives are
omitted consistently with other protocol types until a protocol-schema export consumer is ported.

### Explicit local plugin Store and command migration

`ra_coding::plugins::store::PluginStore` adds local installation and removal. Construct it with
`try_new(product_home: PathBuf)` to receive a `PluginStoreError`, or use the upstream-compatible
`new` constructor, which panics for an invalid home. Construction resolves paths without creating
directories. Its home-resolution error context says `failed to resolve product home`, adapting
the upstream diagnostic's Codex branding.
`install(source: AbsolutePathBuf, id: PluginId)` selects a version from the source;
`install_with_version` accepts an explicit cache version. Both stage the local directory, skip
symlink entries, check the selected manifest's path and bytes, and activate under
`plugins/cache/<marketplace>/<name>/<version>`.

Legacy packages without a version use `local`. Agent Plugins use `1.0.0` when their version is
absent or blank; a portable version string with invalid directory characters maps to `agent-plugins-<24 hex characters>`
without changing manifest metadata. Same-version replacement backs up the previous package and
attempts restoration if activation fails. Failed restoration preserves the backup and reports its
path. New-version activation precedes pruning; an error can leave the new version on disk while
an undeletable older version remains active. This is the upstream filesystem lifecycle.

Legacy command files migrate only in staging to `.codex-plugin/migrated-command-skills`.
The source directory stays unchanged. Plugin migration requires a description, rejects unsupported
runtime template expansion and name collisions, and skips generated skills exceeding 4,000 bytes.
Migration errors emit warnings and do not fail installation. Agent Plugins skip command migration.
The generic `command_migration` profile APIs retain their separate explicit import/description
options; selecting one does not enable startup discovery or change plugin migration defaults.
Their explicit term variants currently rewrite to the literal `Codex`, as in the upstream
`external-agent-migration` consumer. The plugin installation profile supplies no term variants.
That external-agent migration feature is outside the current plugin slice; its product branding
remains undecided until its consumer is ported.

`uninstall` removes the package's version cache and retains persistent `plugins/data` contents.
It does not write enablement configuration or refresh runtime consumers. Store clones share the
source's 128-entry manifest cache; independent stores remain isolated. Revisions include content,
overlay and resource-root identity, with inputs above 64 KiB parsed outside the cache lock.
Standalone manifest APIs continue to use an uncached owner. Product configuration, marketplace
management, downloads, activation into skills/MCP/hooks, and account identity remain outside these
new local operations.

### Read-only Host plugin metadata

`ra_coding::plugins` adds explicit Host package inspection. `PluginId` preserves the upstream
plugin/marketplace key validation, and `manifest::load_plugin_manifest(&Path)` returns an optional
manifest with native `AbsolutePathBuf` resources. Pass an absolute package root; relative roots
are rejected. The parser selects schema-declared Agent Plugins `plugin.json` before the legacy
`.codex-plugin`, `.claude-plugin`, and `.cursor-plugin` locations. An invalid selected manifest
does not fall through to a lower-priority manifest. Agent Plugins retain fixed skill/MCP resources
and the upstream inline `com.openai` extension/legacy overlay precedence.

The `model` module retains generic resource mapping, inline MCP objects and typed hook declarations.
`installed::active_plugin_version` only inspects an explicitly supplied cache directory: `local`
wins, otherwise versions use semantic ordering when both parse and lexical ordering otherwise.
These APIs do not install packages, read product configuration, discover plugins at startup, activate
skills/MCP servers, execute hooks, or provide Executor URI authority. Existing host assembly and
configuration-source behavior are unchanged. This additive surface belongs to the Internal
product crate, rather than the provider-neutral framework contract.

Home-relative Host roots use the current thread's `permissions::AbsolutePathBufGuard` home override;
setting its deserialization base still does not make a relative package root acceptable. Component
paths must retain the Host convention after joining, including at the filesystem root. Codex's
account-backed remote-plugin identity sidecar types and parser are excluded.

### Inherited role tools and explicit restrictions

`ReadOnlySpecialist` and `Planner` now inherit the same tools as `Main` for the selected host and
profile. Shell, patch, web, and collaboration tools follow the ordinary host/profile selection.
Roles do not replace the inherited sandbox or approval policy. `OneOffAnswer` remains tool-free.

Hosts can explicitly select `CodingHost::with_read_only_role_restrictions(true)`. This product
extension, disabled by default, withholds `apply_patch` and the entire collaboration tool group
from specialist/planner roles, including messaging, follow-up tasks, interruption, waiting and
listing agents. It retains shell and web. It removes dedicated tool
entries; shell commands remain subject to the inherited sandbox and role instructions, so this
setting is not a filesystem read-only sandbox. Tool counts, profile floors and prompt fragments
are narrowed by exactly the withheld entries. Role guidance uses the advertised tool inventory.

`Planner` ports three parts of Codex Plan mode: instructions, `update_plan` refusal, and
`request_user_input` behavior. Repository mutations are prohibited by its instructions, builds
and tests may write caches/artifacts, `update_plan` remains declared but returns Codex's Plan-mode
refusal, and root-thread questions carry `isBlocking=true` and await the response. Child-thread
questions retain the root-only refusal. Spawned Planner guidance adapts questions to the parent
agent and returns the plan and unresolved questions to that parent. The embedded upstream template
is retained; emitted guidance adapts unavailable tools, the root/child audience, and plain-text
`<proposed_plan>` markup. It does not promise special client rendering.
Required adaptation text and section boundaries are checked during prompt assembly. Missing or
ambiguous markers, reversed boundaries, or unadapted references to unavailable control tools return
a configuration error instead of silently emitting incomplete guidance. The current template's
rendered text is unchanged by these checks.

The Plan runtime's proposed-plan stream parser and separate plan items, deferred mailbox delivery,
and restrictions on automatic turns entering/leaving Plan mode are not ported. Plans remain plain
assistant text. These are recorded gaps, not a claim of complete Plan-mode parity.

ReadOnlySpecialist reuses the upstream Plan template's allowed/non-allowed operation lists,
including cache-writing builds/tests and prohibitions on formatters or code generation that change
repository files. Its role allowance is 640 estimated tokens, with a 3,360-token prefix ceiling.
Planner's allowance remains 3,072 and its ceiling 5,792; other roles retain 192 and 2,912.
Prompt hashes and the assembly baselines change; tool schemas and
`TOOL_SCHEMA_REVISION` do not.

Mode selection is bound at agent construction, rather than through Codex's mutable turn settings.
Reassemble with another role to change it. Standalone framework tool users can select
`with_mode(ModeKind::Plan)` on `UpdatePlanTool`, `TodoCapability`, or `RequestUserInputTool`;
constructors preserve Default mode. Existing `AgentControl::with_max_depth` still limits spawning
and hides collaboration tools at the limit. Without that opt-in the pinned Codex v2 path, and
Rusty's existing control, impose no depth limit; this change does not add a new depth default.

### Collaboration versions in coding product threads

New product threads select their collaboration version when the first model request is ready
to send. Models outside the catalog or without a declared version fall back to `[features].multi_agent`,
which is enabled by default and selects V1. Threads recorded as `v1` use the `multi_agent_v1`
namespace with `spawn_agent`, `send_input`, `wait_agent`, `resume_agent`, and `close_agent`.
Existing threads with a sampling context or model output and no recorded version initially use
the former host configuration, then record `v2` or
`disabled`. Resume and fork recover the recorded version, including a fork before the first
turn. This migration covers the resumed thread's own tools only. A recorded value this release
does not recognize is kept as recorded, including in a fork. The thread is offered no
collaboration tools unless `[features].multi_agent_v2` overrides it.

V1 uses session IDs for targeting and waits for the final status of any requested agent. The
default `[agents].max_depth` is 1. The next spawn depth controls the entire V1 tool table, so
children at depth 1 have no collaboration tools under the default. The default
`[agents].max_concurrent_threads_per_session` admits six resident spawned agents. A completed
agent holds its slot until it is closed. `close_agent` shuts down the selected subtree.
`resume_agent` reopens a stored session by ID, including its archived rollout if present, and
restores its open descendants. An explicit resume can adopt a standalone session or a child
from another root in the same store. Subsequent cold recovery follows the new parent edge.
If the app server already has the target loaded in another tree, the call returns its current
status and leaves ownership with that tree. The first V1 collaboration
operation after a cold root resume restores that root's open spawned threads. A lower depth limit
applies to new delegation and the tools offered to restored agents. As in Codex, `close_agent`
marks the target's spawn edge closed before shutting it down, and `resume_agent` records the
caller as the reopened agent's open parent. A resume whose edge cannot be written still succeeds
and is logged. Its edge stays closed, so a later cold resume does not restore it. With no rollout
store, recovery uses history held by the live tree.

V1 uses its native namespace unless the host explicitly chooses bare names for its adapter.
The parent receives a model-only `<subagent_notification>` fragment for the child's first final
status after spawn or reopen. Its `agent_path` field carries the same session ID that
`spawn_agent` returned. Delivery adds context without starting another turn.

The V1 tool schemas follow the Codex parameter structure and descriptions. The flat `items`
schema represents all seven input types. This runtime accepts text, URL images, skill selections,
and mentions. It refuses `local_image`, `audio`, and `local_audio` at execution. Workspace images
can be opened with `view_image` and shared via a full-history fork.

The spawn description lists up to five picker-visible models in catalog priority order and
describes inherited-model behavior. A configured `[features.multi_agent_v2].usage_hint_text`
replaces the built-in V1 delegation rules. With configured roles, the schema includes
`agent_type` and shows the configured roles followed by the remaining built-in roles.

The coding product checks requested or configured default models and reasoning efforts against
its catalog before creating a child. A model-only override resets reasoning to that model's
default, including a default with no effort. Model and effort settings from a role file take
precedence when starting a fresh child. A role whose model is not in the catalog skips the
reasoning effort check, as Codex does for fallback model metadata. Registered SDK declarations can also supply role model
settings. Full-history forks inherit the caller's role. This port applies the role's model and
reasoning fields through the existing coding model resolver and inherits the parent's runtime
services. Other Codex role-layer consumers remain separate.

#### V1 collaboration API and rollout format

- `ra-core` adds `AgentControlPort::{send_input, wait_for_agents, close_agent, resume_agent}`
  with default unavailable responses for existing implementations. `SpawnAgentRequest` adds
  `with_input`, `with_model`, `with_reasoning_effort`, `with_invoking_model`, and
  `with_reasoning_effort_label` with corresponding accessors.
  `InterAgentCommunication::from_user_input` carries structured messages.
  `ModelSettings::without_effort` clears the run-layer effort override.
- `RolloutThreadStore` adds `spawned_thread_lineage` and `reopen_spawned_thread`, plus
  Codex's agent graph operations `upsert_thread_spawn_edge`, `set_thread_spawn_edge_status`,
  and `list_thread_spawn_children` with the new `ThreadSpawnEdgeStatus`. These opt-in methods
  default to keeping no edges and support V1 recovery on existing stores.
- `RolloutThreadDirectory` reconstructs the current spawn graph from
  `thread_spawn_edges.jsonl` beside the rollouts. Codex keeps these edges in its state
  database, which is optional here. A spawned thread with no explicit edge or removal
  inherits the open edge from its session metadata, matching Codex's backfill from spawn
  sources. A status update applies to the child's current edge, preserving its parent.
  Archiving, deleting, and listing by parent or ancestor follow the current graph. A
  deletion records the removal of the thread's current edges and prevents fallback to
  earlier parents. Rollout files gain no new record type.
- `ra-runtime` adds `AgentControl::with_resident_agent_limits`. `SpawnedAgentFactory` adds
  default `owns_agent_type` and `configure_spawn` methods for host-owned declarations and
  settings. `AgentControl::live_agent` reads a tree's current status by session ID.
  `AgentControl::set_live_agent_lookup` connects V1 resume to the host's loaded-thread lookup.
- `ra-tools` adds `MULTI_AGENT_V1_NAMESPACE` and the `CollaborationKind` variants
  `SpawnAgentV1`, `SendInput`, `WaitAgentV1`, `ResumeAgent`, and `CloseAgent`. The
  `is_v1` accessor identifies these variants. `CollaborationTool` adds the
  `with_spawn_defaults` and `with_v1_spawn_description` builders.

The product protocol regressions exercise the exact V1 parameter descriptions and item shape,
usage-hint replacement, the shared ID between spawn, wait and notification, model and effort
validation before invoking a child, model-only effort reset, role precedence, a resume whose
edge cannot be written, and a descendant resumed under a new parent across a cold resume.
Runtime and session regressions cover the V2 control path and rollout recovery.

Children in product V2 threads, including the children of a migrated thread and a spawned thread
resumed on its own, follow Codex's V2 rule: a child can delegate only if its current model's
catalog entry explicitly declares V2. `CodingHost::with_spawned_agent_collaboration()` no longer
affects product-configured threads. A child whose model declares V2 can gain collaboration tools
even if the host never opted spawned agents in, and a child whose model does not declare V2 loses
them even if the host did.

Product-configured thread factories offer the selected version's collaboration tools to eligible
threads on the default `Core` tier, including when the host omitted `CodingHost::with_collaboration()`.
Product version selection controls availability. For these threads, `with_collaboration()`
establishes a host namespace choice and contributes to migration of old threads with no recorded
version. Direct assembly and thread factories without product configuration still use the host
opt-in and the selected profile.

Product presets can set `[features].multi_agent_v2 = true` to enable V2 for root threads whose
model is outside the catalog. This overrides a recorded version and takes precedence over
`[agents].enabled = false`. To disable collaboration on product threads, remove or turn off the
V2 feature override and set `[agents].enabled = false`.

At the Codex baseline, a new thread locks its version when the full turn context is built,
before input hooks. Rusty Agent locks when the first sampling request has been prepared, at
the point where the runtime writes the rollout turn context. If `UserPromptSubmit` blocks the
first turn, or preparation fails before that point, the next turn can select a version with a
different model. This also applies after unload and resume if the rollout contains only run
boundaries and input or hook context. During preparation, the tool gate reads the model
name from `RunContext::resolved_model_name()`. The lock uses the model selector of the prepared
request. If the names differ, tool availability for that turn can differ from the stored version.

Product V2 threads now read Codex's `[features.multi_agent_v2]` tool table:

- `tool_namespace` names the namespace the tools are advertised in (default `collaboration`).
  The namespace must differ from every enabled collaboration tool's name because tool routing
  reserves that shape for deferred top-level tools.
- `disable_native_tools = true` offers no collaboration tools; the thread still records `v2`.
- `disable_direct_message = true` leaves out `send_message` and `followup_task`.
- `wait_agent_enabled = false` leaves out `wait_agent`; `min_wait_timeout_ms`,
  `default_wait_timeout_ms` and `max_wait_timeout_ms` bound its timeout.
- `usage_hint_text` is appended to the `spawn_agent` description.
- `max_concurrent_threads_per_session` counts the root, so a thread's tree runs one fewer spawned
  agent at once. The default of 4 allows 3, where product threads previously allowed 4; hosts
  without product configuration keep `AgentControl::new()`'s 4.

Product V2 threads also send Codex's multi-agent role instructions as a developer message before
each sampling request:

- Root sessions (CLI, VS Code, exec, MCP, custom and unknown sources) receive the root role;
  `ThreadSpawn` children receive the sub-agent role. Internal sessions and other sub-agent sources
  receive none.
- `root_agent_usage_hint_text` and `subagent_usage_hint_text` replace the role text verbatim, and
  an empty value suppresses it. Otherwise the current model's catalog role text is used, wrapped
  in `<multi_agent_role>` markers, and then the built-in text. An empty catalog text also
  suppresses the role.
- Composed role text keeps Codex's prose verbatim apart from the standard checklist-tool filter.
  The appended direct-call guidance and wait advice follow the coding product's tool configuration
  and per-model delegation gate. The recipient example uses the effective namespace. Codex's
  `functions.exec` sentences are omitted because there is no code mode.
- The message is rebuilt for every request from the request's model rather than recorded in
  history, so switching models replaces or removes it.
- `subagent_developer_instructions` replaces `developer_instructions` for V2 spawned children; an
  empty value removes them, and leaving it unset keeps the parent's.

The same V2 sessions receive a separate `<multi_agent_mode>` developer message. Set
`features.multi_agent_v2.multi_agent_mode_hint_text` to override both mode branches. If unset, the
current model's `mode.hint_text` takes precedence over its branch text and the bundled text.
Effective Ultra reasoning selects the proactive branch. Other efforts select the explicit-request
branch. Empty overrides suppress the message, and custom text has a 400-token limit. An explicit
supported turn effort overrides a configured or catalog Ultra default. Set
`model_reasoning_effort = "ultra"` in product configuration to select Ultra. The app server's
existing experimental `multiAgentMode` fields are accepted and ignored.

Providers constructed from product configuration use the Responses wire protocol. The feature
selects the collaboration version. For Chat Completions or Anthropic through an explicit resolver,
choose bare names by calling `CodingHost::with_collaboration()` followed by
`CodingHost::with_collaboration_namespace(None)`, including for product-configured threads. That
explicit host choice takes precedence over `tool_namespace`, because these adapters reject
namespaced tool definitions.

### Context filters see the request's resolved effort

`ContextFilterRequest` gains `with_effort` and `effort`. The runner attaches the request's resolved
`Effort` from its merged model settings (provider, model, agent and run layers), so a filter can
tell an explicit effort from a product default. The value is `None` when no layer sets an effort.
Settings a provider adapter carries outside `ModelSettings::effort`, such as product reasoning
extensions, are not reflected. This is an addition beyond the Agents SDK, whose
`CallModelData` carries `model_data`, `agent` and `context`. Code that constructs
`ContextFilterRequest` itself is unaffected; `effort()` returns `None` until `with_effort` is
called.

### Explicit Host skill discovery

Host disk discovery is disabled by default. Enable it with
`CodingHost::with_skill_discovery(SkillDiscoveryConfig::new())`, using the types in
`ra_coding::skills`. This discovers the workspace's `.rusty-agent/skills/` and any explicitly
selected `PluginSkillRoot` directories. Each plugin supplies its owning root and namespace;
recursive discovery is the default, with `DirectChildren` available for Agent Plugin layouts.

`with_config_rules(SkillConfigRules { entries })` applies Codex's ordered enablement rules after
product filtering, plugin qualification, and canonical-path deduplication. Each `SkillConfigRule`
contains a `SkillConfigRuleSelector::Name(full_name)` or `::Path(canonical_document_path)` and
an `enabled` boolean. Every matching rule is applied in order; later rules override earlier ones,
including across name and path selectors. Name selectors affect every matching document. Disabled
entries remain in the catalog with `enabled = false`, and are omitted from the model's catalog.
Reenabling a skill preserves `policy.allow_implicit_invocation = false` and product restrictions.

The default rules are empty. Build rules from configuration entries with
`SkillConfigRules::from_configs([SkillConfig { path, name, enabled }, ...])`, passing entries in
increasing precedence order. As Codex's `[[skills.config]]` loader does, it canonicalizes existing
paths, trims names, ignores entries with an empty name or with both or neither selectors, and lets
a repeated selector replace its earlier rule. `SkillConfig` implements serde for host configuration
files; this API does not read Codex's user/session TOML layers. Relative paths are ignored with a
warning, because there is no configuration base directory to resolve them against. Directly
constructed `SkillConfigRules` are used as given: names match exactly, and path selectors are
native `PathBuf` values in place of Codex's `PathUri`.
Rules only affect discovered Host entries; Executor and Cloud providers keep their own enablement.

`with_allowlist(["release", "acme:review"])` is an explicit product extension applied after these
rules. It selects complete, case-sensitive names after plugin qualification. No allowlist retains
all discovered Host entries, including disabled ones; an empty allowlist selects none. Allowlisting
a disabled skill retains `enabled = false`; enabling a skill cannot bypass the allowlist.
**The allowlist is a context filter, not a sandbox.** Excluded skill files remain on disk and
can still be read by `read_file` or shell commands under their existing permissions. Discovery
adds no filesystem grants and does not authorize plugin scripts, MCP servers, or hooks. External
plugin files still require an ordinary file/command tool with appropriate access.

Only metadata enters the run catalog. Host entries use file locators and ordinary file tools;
Executor and Cloud entries keep `skills.list` / `skills.read`. Allocation follows Codex's
`render_catalogs` entry point: Cloud is rendered first with a cap of `total - total / 4`, then
Executor and Host share the budget left after Cloud's actual metadata cost. If filesystem entries
are omitted and a joint probe can retain every source's entries, the Cloud cap is lowered and
both buckets are rendered again. Description truncation alone does not trigger rebalancing.
Cloud preference for matching qualified names applies only to Executor; matching Host entries
remain in the Host catalog. Source ordering, aliases and Host full descriptions are preserved.
Core surfaces retain Host catalogs while omitting the namespace tools.

Each run uses the upstream first-step allocation with no previous world-state snapshot. Rusty
does not retain the Cloud cap or its catalog fingerprint across steps/resume. Host and Executor
inventories refresh on each new run and remain fixed within that run; this is the existing Rust
run-based adaptation of Codex's step-based lifecycle.

`agents/openai.yaml` policy preserves `allow_implicit_invocation` and `products` restrictions.
Choose a restricted product with `with_restriction_product(SkillProduct::Codex)` when needed;
without a product, product-restricted entries are excluded. Invalid optional metadata is ignored.
Presentation metadata and dependency declarations are validated for parsing but do not install
UI assets or dependencies. The legacy merged `with_skill_catalog` extension remains exclusive
with Host discovery and available namespace providers.

`SkillListQuery::executor_roots` now supplies selected authority ids and canonical local paths to
providers. Unselected executor authorities are removed before prompting, listing, or package
resolution, so a direct read now reports `skill package is not available` for them. The default
tool schema, default static prompt, and schema revision are unchanged.


### Per-turn coding search fallback

`CodingHost::with_web_access` preserves the released local-function behavior on every protocol.
`with_web_access_fallback(access)` instead keeps native Responses search and selects local
`web_search`/`web_fetch` on Chat and Anthropic turns. It preserves existing `with_web_search`
settings; calling `with_web_search` afterward updates settings without removing the fallback.
Selecting legacy `with_web_access` removes both native configuration and the fallback. Selecting
fallback afterward restores default native settings if needed.

Cached remains the default. A plain `WebAccess` fallback can satisfy only Live mode without
additional search options. It does not automatically turn Cached into Live; the existing
permission-profile mode resolution still applies. Use `with_web_access_fallback_adapter` and
`WebSearchFallbackAdapter` for a backend that explicitly supports Cached, Indexed, domain filters,
location or context settings. The adapter receives `WebSearchPolicy` and returns an implementation
bound to the complete policy. Cached does not expose `web_fetch` or recommend it in result guidance.
`WebSearchTool::with_fetch_guidance(false)` supports search-only result guidance while preserving
the default web pair. Fetch domain restrictions are a
Rusty product policy, including adapter enforcement during redirects. Unsupported policies omit
the local candidates while retaining available native Responses search.

`CodingWebSearch::enabled` is the common capability gate (default true); `supported` continues to
mean hosted endpoint support. `mode_for_turn` now returns only the effective permission-resolved
mode, independent of either support gate. `prefer_standalone` explicitly selects an available
fallback even on Responses turns. An unrelated same-name dynamic/MCP function does not suppress
hosted search. Hosted history replay into Chat remains unsupported.

`ToolAvailability::DynamicForProtocol` and `Tool::is_enabled_for_protocol` are opt-in extensions.
Ordinary callbacks retain their existing order before model resolution. The new callback runs
once after model resolution, before final collision handling, discovery caching and budgeting.
Agents without protocol-dependent candidates retain the original early collision/discovery/budget
error order. For an agent with any such candidate, the entire frozen inventory is finalized after
model resolution, including errors involving only ordinary tools. A model-resolution failure can
therefore precede an ordinary-tool collision or budget error in that explicitly selected path.
Approval recovery resolves an already-issued local candidate by its original lookup key and
recipient binding without reselecting its protocol shape. Protocol-dependent candidates do not
participate in the reconstructed discovery surface, so they cannot shadow an approved MCP tool.
The coding fallback candidates carry the adapter-owned binding
`{"coding_web_fallback":"web_search"}` or `{"coding_web_fallback":"web_fetch"}`. This distinguishes
their approvals from same-name resolver functions that have no recipient binding. The marker stays
in approval checkpoints; it does not change model tool definitions or replay input.
Fallback recovery also checks the current common capability gate, effective mode and domain scope
before binding the backend. If current access constraints no longer permit the issued policy, the
call fails closed. Otherwise it retains the issued policy, including its location/context guidance;
loosening current settings does not widen an approved call. This is a coding-product policy.
`HostedToolResolver::resolve_with_tools` defaults to the existing
resolver and optionally exposes the actual enabled local handlers to product adapters.

Protocol-selected search candidates are omitted from the stable inventory. Tool Use now permits
the tools actually declared in the request, changing the stable prefix hash. Schema revision is 11.

### Native Responses web search declarations

Use `ra_model::openai::responses::web_search::WebSearchTool::to_definition()` with
`AgentSpecBuilder::hosted_tool` to declare native search. The framework constructor preserves
`search_context_size="medium"`, optional filters and location, explicit `external_web_access=false`,
content kinds and image settings. Image search automatically includes `web_search_call.results`.
Hosted declarations participate in the real request tool table, budgets and tool-choice
reconciliation. A hosted-only agent retains `auto`/`required` before its first request;
`ToolChoice::Tool("web_search".into())` produces the native built-in selector, as in the SDK.
That selector is reserved even when an ordinary function has the same name.

`AgentSpec::tools()` remains the local-handler projection for compatibility;
`declared_tools()` exposes the ordered local/hosted union. `clear_tools()` clears both kinds,
while `clear_hosted_tools()` removes only hosted declarations. Runtime handler replacement
preserves interleaving. `ToolSurface::tools()`/`into_tools()` likewise project local handlers;
use `hosted_tools()` and `model_definitions()` when inspecting the complete advertised table.

Coding hosts now assemble native Responses search by default. `with_web_search(CodingWebSearch)`
selects disabled, cached (default), live or indexed mode, configured context/domains/location and
explicit model/endpoint capabilities. Codex's per-turn permission-profile resolution is preserved:
unrestricted execution prefers permitted live search, and endpoints without external access fall
back to cached search or disable it. This does not add network authorization policy.
`with_web_access` explicitly selects the existing local `web_search`/`web_fetch` extension.
Native assembly does not require that backend or advertise a separate `web_fetch` function.
Each turn resolves native search against its selected protocol: coding hosts omit it for Chat
and Anthropic. Explicit framework Responses declarations still fail on those adapters.
Use the WebAccess extension to select local web functions for those protocols.
The coding prompt's stable "Available tools" inventory lists only local entries, because whether
a turn declares hosted search depends on its protocol. Its Tool Use rule permits tools actually declared in the request, which changes the stable prefix hash.

These changes are implemented and awaiting review. No release version has been selected.

### Hosted tool records and tool-choice resets

Responses now retains file search, web search, image generation, code interpreter, and
server-executed tool search items in history. Replays preserve their provider payloads except
for output-only `created_by`, which the upstream input projection removes. Unknown output
types warn and are skipped; known unsupported actions, approval requests, and program items
still fail. Input-only computer, MCP approval, local shell, and apply-patch output items also
warn and are skipped when returned as model output, matching the framework contract.
Provider-executed tool activity without a message now requests another model turn, including
a response containing only `mcp_call` (previously it ended with empty final output).

`AgentSpecBuilder::reset_tool_choice(bool)` defaults to `true`, matching the framework contract.
Reset policy belongs to the public agent and uses its cumulative run usage, including hosted
calls but excluding server tool search records. Set it to `false` to retain an explicit choice.
A reset clears every resolved choice to `None`, including `auto` and `none`; layers are unchanged.
Tool-surface reconciliation preserves declared hosted entries as well as local tools. With no
formal declarations, the existing dynamic-availability downgrade remains unchanged across
providers. Hosted tools supplied only through legacy `extra_body` remain invisible to this
neutral inventory; use the formal WebSearch declaration to avoid losing `auto`/`required`.

The generic context estimator still counts image-generation base64 results as text. Large image
results can therefore inflate token estimates; porting the adapter's fixed image estimate remains
follow-up work.

These changes are implemented and awaiting review; no release version has been selected.

## 0.3.0

This section lists the incompatible changes from 0.2.x.

### Model settings resolve by named layer

Model settings now resolve in provider → model → agent → run order. For scalar settings, the last
layer that sets a value wins. Model registration defaults fill fields the agent and run leave
unset; this is a deliberate registry extension and differs from the OpenAI Agents SDK, which
discards all implicit model-specific defaults when the agent has any explicit model setting.
`retry` continues to merge across layers.

`metadata`, `extra_headers`, and `extra_query` replace the whole map. Use
`with_metadata_map`, `with_extra_headers_map`, or `with_extra_query_map` with an empty map to clear
an inherited value. Provider-bucketed `extra_body` uses a local shallow merge of top-level keys:
later layers replace the complete value for a matching key, including nested objects. This is not
the SDK's `extra_body` behavior (which replaces the map); the SDK's `extra_args` uses a shallow
top-level merge, but it is a separate API.

`timeout` follows the same later-layer-wins rule; the run deadline remains controlled by
`BudgetLimit`. `max_tokens` in `ModelRegistration::with_defaults` is only a default. Declare a hard
model limit with `ModelRegistration::with_max_output_tokens`; requests above it now fail with a
configuration error before calling the model instead of being silently truncated. Provider
requirements such as Anthropic's fallback `max_tokens` remain in provider defaults.

Custom `ModelResolver` implementations that know a model's hard output limit must attach it to the
resolved model. After constructing `ResolvedModel`, call `with_output_token_limit(limit)`:

```rust,ignore
ResolvedModel::new(selector, model, provider_defaults, model_defaults)
    .with_output_token_limit(4_096)
```

Without this declaration, the runtime cannot enforce that model's hard limit.

`ModelSettings::resolve` has been removed because its four same-typed positional layers were easy
to pass in the wrong order. Build the layers by name; any layer you omit is treated as empty:

```rust,ignore
SettingsLayers::new()
    .with_provider(&provider_defaults)
    .with_model(&model_defaults)
    .with_agent(&agent_settings)
    .with_run(&run_overrides)
    .resolve(&provider_key)
```

The `ModelSettings` serialized schema is now version 2 so an explicitly empty map remains distinct
from an unset map. When reading schema version 1 settings, empty `metadata`, `extra_headers`, and
`extra_query` maps are treated as unset to preserve the old format's meaning, and the in-memory
settings are upgraded to version 2 for subsequent writes. Schema version 2 empty maps continue to
clear inherited values. Resolved trace settings retain their own schema version because their
shape did not change.

### Run limits follow the framework defaults

`ra_runtime::runner::DEFAULT_MAX_TURNS` is now 10 (previously 32). An exhausted turn
limit returns `Error::Budget { kind: BudgetKind::MaxTurns, .. }` before the next model
request. The existing `Error::Run` checkpoint wrapper retains that classification and exposes
the generated history through `error.run_state()`, adapting the SDK error's `run_data`.
A final answer on the last allowed turn still succeeds. Install a `RunErrorHandler`
to produce a final delivery on exhaustion; returning `None` from the handler preserves the error.
`AgentTool` defaults to 10 nested turns and applies its failure policy to exhaustion.

`RunConfig::with_max_turns` accepts either a number or `None` for unlimited turns.
`AgentToolBuilder::max_turns` accepts a number; `None` selects the default 10 turns,
matching the SDK's `as_tool(max_turns=None)`. Omitting the call also keeps 10.
Both builders accept zero, which exhausts before any model request, and are no longer
`const fn`. `RunConfig::max_turns()` now returns `Option<u32>`; callers must handle `None`.

`RunConfig::with_budget` keeps the configured turn limit when the supplied `BudgetLimit` has
none, so setting only a token ceiling no longer drops the turn limit. A turn limit in the
supplied budget still replaces the configured one; use `with_max_turns(None)` for unlimited
turns.

Function-tool concurrency is unlimited by default. `with_max_function_tool_concurrency`
accepts a positive number or `None`; its getter now returns `Option<usize>`, and its builder
is no longer `const fn`. This changes the global dispatch cap only: bare `ToolOptions`
remain `Exclusive`, while macro-generated function tools remain `Parallel`.

`CodingHost::build_run_config()` explicitly selects unlimited turns, following Codex's coding
loop, and keeps function-tool concurrency at 8. To retain the previous product turn ceiling,
apply `with_max_turns(32)` to that config. Other hosts keep the framework defaults unless they
select their own limits.

RunState schema 14 saves the turn limit, including explicitly unlimited runs. A resumed run
uses its saved limit and spent turns even if the new request supplies a different limit.
Tokens and deadlines remain configuration supplied on each continuation.

Checkpoints written before schema 14 carry no turn limit, so they resume under the limit the
request supplies, which is then saved. With the new default of 10, an older paused run that
has already used 10 or more turns fails with the turn-limit error as soon as it resumes. To
resume such a run under its original default, configure `with_max_turns(32)` for that
continuation. In coding products, a checkpoint that predates schema 14 instead adopts the
host's new unlimited policy. Checkpoints that already save a finite limit retain it on resume;
the new host policy does not rewrite an in-progress run's saved limit.

### Coding permission modes move out of core

Replace `ra_core::permission::PermissionMode` with `ra_coding::CodingPermissionMode` in
coding products. Its labels, Display output and camelCase serde spellings are unchanged.
Replace `with_permission_mode(mode)` with `with_permission_policy(mode.policy())`.
Provider-neutral hosts can omit the policy entirely to retain normal SDK approval behavior.

`PermissionScope` and `ToolOptions::with_permission_scope` are replaced by the open
`ActionClass` identifier and `ToolOptions::with_action_classes([class, ...])`. The plural
builder sorts and deduplicates classes. An empty list is unclassified; it does not inherit
Execute. ToolOptions schema 2 reads legacy schema 1 `permission_scope`, including the old
implicit Execute default. Built-in adapter constants are in `ra_tools::action_classes`:
`READ`, `EDIT`, and `EXECUTE`. Generic adapters below ra-tools declare their local effects
without depending upward on the coding product's vocabulary module.

`ActionClassPolicy` is an optional local runtime extension, separate from the framework
approval contract. `allow_only` checks every declared class before rules; matching rules
precede `auto_allow` and `auto_allow_all`. Restricted and class-based automatic approvals
require a nonempty class list. Disabling prompts changes only `prompts`: it preserves the
restriction, automatic approvals and rules. Coding settings apply this overlay only for
`AskForApproval::Never`; other policies preserve the base engine, including an absent policy
and DontAsk. Framework automatic approval does not bypass tool-internal approval or sandbox checks.

The unused callback types `ToolApprovalHandler`, `ToolApprovalDecision`, `ToolApprovalAllow`,
`ToolApprovalDeny`, `ToolPermissionContext` and `PermissionUpdate*` have been removed without replacements. Use the existing tool approval
contract and pending interruption APIs.

### Sticky decisions belong to their agent

An `always` answer now binds the exact tool identity and its owning agent, across handoffs and
JSON checkpoints. `matches_origin_for_agent` evaluates these rules. Name-only `matches` and
`matches_origin` return false for agent-owned rules, because their inputs cannot prove ownership.
Configured rules without an owner retain their wildcard behavior.

Rust uses the registry-unique `AgentId` as durable ownership rather than Python object identity.
Hosts must preserve those IDs when rebuilding an agent registry; assigning an existing ID to a
new capability intentionally reuses that logical identity. This is the necessary adaptation for
an owned, serializable Rust agent graph. Sticky answers without agent provenance return a caller
error before recording any answer; the host may still answer that call once.

RunState schema 15 records the new rule field. Reading schemas through 14 drops ownerless
session rules, so future calls require fresh approval. Exact pending-call answers remain intact.
The migration runs only for old schemas. A current-schema rule is not silently discarded.

### Callback-local executor skill read permissions

Coding skill reads now construct an accessor inside each callback using that callback's
`RunContext`: its baseline comes from the model step's captured `CodingThreadSettings`, while
session and originating-turn `request_permissions` grants are read live. Because permission
requests serialize tool execution, later `skills.read` calls in the same response see an approved
grant. A baseline update published during a step takes effect on the next step; outstanding calls
retain their issuing step's baseline. Turn grants expire with the turn. No ContextProcessor or
per-step refresh hook is involved, including in caller-managed continuations.

The earlier development version incorrectly froze grants at model-step preparation and reused
bind-time baseline settings. Its same-step denial behavior has been removed.

Legacy sandbox policies keep their existing read semantics within explicitly selected skill
roots. Configure an optional skill-read filter with
`CodingThreadSettingsAdapter::with_file_system_read_policy(FileSystemPermissions)`. This builder
now returns `Result<Self>` and validates entries immediately; an explicitly empty filter denies
all live skill reads. For a named profile, register the legacy policy with `with_profile`, then
attach the skill-read entries with `with_file_system_read_profile`; both builders validate before
installation. A named selection selects both components; a legacy sandbox selection clears the
skill-read component. Preloaded discovery contents still do not reopen the main prompt. Host and
Cloud keep their existing source lifecycles.

**The extra skill-read filter is a product extension, not a filesystem security boundary.** It
applies only to executor skill reads and live skill injection. Other tools, including `read_file`
and shell commands, retain their own policies and can read a file excluded by this filter.

`SkillReadContext` has one executor variant, `Executor { access }`. Providers must read through
`access.read_text`; the pre-release raw `Workspace` variant and `ExecutorWithPermissions` variant
have been removed. Standalone callers can create an accessor with
`SkillExecutorAccess::new(workspace, None)`, explicitly retaining their selected-root contract.
`SkillExecutorAccessPolicy::capture` now receives the current callback's `RunContext` and returns
optional immutable `SkillFilePermissions`. `same_permissions` compares full captured values;
there is no string cache key or JSON encoding of native cwd, home, or temporary-directory paths.

Pagination keeps a weak filesystem identity and the captured permission object, compared by value.
File edits alone retain the cached snapshot. Changed access rereads and revalidates the cursor;
a denied read returns `failed to read skill resource`, while changed contents after an allowed
cache miss produce the existing stale-cursor error.

Local descriptor checks reject a deny matching either the requested path or the opened target.
Policy roots and literal glob prefixes use Codex's `canonicalize_preserving_symlinks` and
`should_preserve_logical_path` rules. Paths containing nested symlinks retain their complete
logical spelling; an allow or deny on such a link does not expand to its canonical target.
Without a nested symlink, top-level aliases such as macOS `/tmp` and `/var` are resolved.
Missing descendants are normalized through the first existing ancestor using the same rule.
The resource is opened once through its selected directory capability and read from that same
descriptor. The earlier development version's full symlink resolution and nested-alias test
expectations have been removed.
This adapter does not provide Codex's separate kernel-sandboxed filesystem worker. Restricted
reads use descriptor paths on macOS/Linux; other platforms return Unsupported. Linux and complete
platform `Minimal` defaults are not newly verified by these changes. The local descriptor adapter
and the skill-only filter remain conditional review recommendations awaiting user confirmation;
this record does not treat the reviewer recommendation as user acceptance.

The existing `Capability::contribute_turn_input` callback now takes
`(&self, context: &RunContext, input: &[ModelInputItem])` so live explicit skill injection receives
the same step settings as tool callbacks. Existing implementations must accept the new parameter;
the default still returns no messages. No permission types enter the provider-neutral core, and
tool schemas and persisted run-state formats do not change.

### Contextual input contributions and skill mentions

`Capability::contribute_turn_input` is an optional runtime extension for contextual messages;
SDK dynamic/system instructions keep their existing behavior. The runner supplies only newly
accepted input, excluding session history and input dropped by a session callback. Blocking input
guardrails run first. Returned messages enter authoritative history atomically after all installed
contributors succeed; they reach Session persistence and rollout recording as ordinary items.

RunState schema 16 adds `pending_input_contributions`, defaulting to an empty list for old states.
It retains accepted input across a failed or cancelled contribution and is cleared after commit.
Errors at this new preparation boundary carry a checkpoint. Older runtimes preserve the field as
unknown data but cannot finish the pending contribution before inference. Existing model-error
checkpoint rules are unchanged.

Explicitly configured Codex skill catalogs now load `$name` or `[$name](path)` selections before
inference. Extension main prompts are bounded to 8,000 UTF-8 bytes, names to 256 and locators to
1,024; full resource metadata and `skills.read` contents remain intact. Core Host skills retain
complete documents and locators, while Agent Plugin documents use the 8,000-byte bound. Hidden
skills remain explicitly invocable; disabled skills do not. The merged `skill` compatibility
extension and sandbox `load_skill` retain their separate contracts.

Selected `<skill>` user-role fragments remain in model history but are hidden from client thread
items and excluded from stored/user-fork turn boundaries. Marker recognition also handles older
records without annotations. Core Host text links expand `~` and require absolute native paths;
`file://` and relative text links are rejected. Only structured Skill inputs resolve relative paths
against the process cwd.

`SkillCatalogPromptConfig::with_required_skills(environment_id, names)` opts into source-scoped
prerequisites. It checks enabled discovery entries bound to that environment before each model
call, without reading their bodies. Core surfaces retain these checks even when namespace tools
are withheld. Reconfigure the selected requirements on the next run or checkpoint resume to
remove an environment requirement; no environment manager or OpenAI account backend is added.

### Dynamic instructions are system instructions

Static, synchronous, and asynchronous instruction callbacks now all supply the model's system
instructions, as `Agent.get_system_prompt` does in the OpenAI Agents SDK. A callback runs once per
prepared model turn, and its text no longer enters conversation input or the session. Each
provider adapter places it where its protocol expects system text: Responses `instructions`, a
leading Chat Completions system message, or the Anthropic `system` block.

| Change | Who is affected | What to do |
| --- | --- | --- |
| Generated instructions are sent as system instructions instead of a trailing user message | Agents built with `AgentInstructions::dynamic` / `dynamic_fn`, or with `AgentSpecBuilder::dynamic_instructions` / `dynamic_instructions_fn` | Nothing, if system placement is what you want. To keep the old trailing-user placement, use `AgentInstructions::dynamic_tail` or `dynamic_tail_fn` |
| `ResolvedInstructions` gains a `Tail` variant; `Generated` now means system text | Code that matches `ResolvedInstructions` exhaustively | Add a `Tail` arm. Handle `Generated` as system text |
| Capability assembly no longer trims static instructions, and no longer rejects generated instructions | Hosts that relied on surrounding whitespace being removed, or on the rejection | Trim the text yourself if you need it trimmed. Only a tail source is still refused |
| Empty instructions follow each provider's wire contract | Hosts that inspect requests | Responses sends an empty string, Chat Completions omits the system message, and Anthropic omits the `system` field |

New in 0.3.0: `AgentInstructions::dynamic_sync_fn` and `dynamic_async_fn`, and the builder methods `dynamic_instructions_sync_fn` and `dynamic_instructions_async_fn`.

### `WorkStateHandle` is removed

`ra_core::state::WorkStateHandle`, `ToolServices::with_work_state`, and
`ToolServices::work_state` are removed. They were the mount point reserved for a graph
orchestration engine that is no longer planned, and nothing in the framework read them.

Keep cross-run task state in your application and reach it from tools through
`RunContext::app_context`. A fixed workflow is ordinary Rust control flow around
`Runner::run` calls. `RunState` keeps its `work_state_ref` and `graph_cursor` fields, so
checkpoints written by earlier versions still load.

### `ApplyPatchResult::output` becomes the reader (announced in 0.2.2)

The `ApplyPatchResult::output` constructor deprecated in 0.2.2 is removed. The `output_text`
reader is renamed `output`, matching the field name in the OpenAI Agents SDK. The optional
status and output values, their defaults, and the `with_output` / `with_status` builders are
unchanged.

| 0.2.x | 0.3.0 |
| --- | --- |
| `ApplyPatchResult::output(text)` | `ApplyPatchResult::default().with_output(text)` |
| `result.output_text()` | `result.output()` |

Use `with_output` to construct a result; it is also available in 0.2.2.

## 0.2.0

Session I/O takes `SessionPath` in place of `&str`, several sandbox request types are built
through constructors and read through accessors instead of public fields, and a few sandbox
defaults and error codes follow the OpenAI Agents SDK.

| Change | Who is affected | What to do |
| --- | --- | --- |
| Session I/O takes `SessionPath<'_>` (eleven path-taking methods), and `validate_path_access` returns `PosixPath` | Third-party backends that implement `SandboxSession` | Take `SessionPath<'_>` and read its text with `as_str()`; callers pass `path.into()` |
| `ra_sandbox::listing::parse_ls_la` is deprecated in favour of `try_parse_ls_la`, which returns a `Result` and fails the whole listing when a permission field is invalid | Hosts that parse `ls -la` output themselves | Switch to `try_parse_ls_la`. The old function keeps its signature and lenient behaviour and only adds a deprecation warning |
| An `ls` whose output cannot be parsed reports `ListingUnreadable`, which is not retryable | Hosts that route on error codes | Do not retry it as a transport error |
| `PermissionsParseError` gains `ReadFlag`, `WriteFlag`, and `ExecFlag` | Code that matches the enum | The enum is `#[non_exhaustive]` and already needs a wildcard arm; distinguish the three flags if you need to |
| `ConcurrencyLimitError` messages use the SDK's configuration field names | Code that compares error strings | Match on the variant instead |
| `SandboxSessionEventBase::with_ts` is no longer a `const fn`, and timestamps are truncated to whole microseconds | Callers in a const context, or code that relies on nanosecond precision | Drop the const use; read timestamps at microsecond precision |
| Numeric timestamps are parsed as the SDK parses them: a millisecond threshold, negative values, and years 0001 to 9999 | External event sources that write numeric timestamps | Write values above 2e10 as milliseconds, or use RFC 3339 |
| A run-level capability and a sandbox agent capability of the same family are refused | Hosts that install the same family in both places | Install each family in one place |
| `SandboxAgentConfig::new()` and `default()` mean "the default capability set", no longer "no capabilities" | Runs that build a sandbox agent with `new()` and inject no default set: they used to run without capabilities and are now refused with a configuration error before a session is created | For the default set, call `SandboxRunConfig::with_default_capabilities(ra_tools::sandbox::default_capabilities)` on the run or build the agent with `ra_tools::sandbox::sandbox_agent_config()`. For no capabilities, use `SandboxAgentConfig::empty()`. `new().with_capability(..)` is unaffected |
| Capability sampling parameters deep-merge `extra_body` | Hosts that relied on a later capability replacing an earlier one's object wholesale | Have the later capability write different keys |
| `ExecRequest`, `PtyStartRequest`, `PtyWriteRequest`, and `CreateRequest` have private fields | Hosts and backends that build them as literals or read their fields | Build them with `new` plus `with_*` / `as_user` (new: `PtyStartRequest::with_timeout_s`, `CreateRequest::with_snapshot_source`, `ExecRequest::without_user`), and read through the methods of the same name, such as `request.command()` |
| The integer inside `PtyProcessId` is private | Code that writes `PtyProcessId(n)` or reads `.0` | Use `PtyProcessId::new(n)` and `.get()` |
| `UnsupportedScheme` and `EphemeralMountRemoval` have private fields | Code that reads them | Use `scheme()` on the former; build the latter only through `new` and its two constructors |
| `SandboxErrorDetails` is `#[non_exhaustive]` | Code that matches it exhaustively | Add a wildcard arm |

### Executor plugin delivery boundary

Explicit selected roots flow through `ExecutorCapabilityDiscoveryCache`,
`ExecutorPluginProvider`, the bound filesystem and `PluginMcpProvider`. Resource descriptors retain
the environment that owns their URI. Declaration loading and policy overlays return values;
`executor_plugin_hook_sources` returns only admitted inline cleanup sources from a supplied step
snapshot and enabled-tool lookup. These entry points do not constitute an effective config loader,
a global MCP registry or hook execution. Their callers own activation, registration, dispatch and
refresh through the product's corresponding consumers. A missing executor resource remains a
failure even when an identically named Host file exists.

### Executor review corrections

The environment-info RPC timeout is 30 seconds and the environment-status RPC timeout is
10 seconds, matching the source defaults. The session-recovery regression uses the production
environment-info timeout.

Linux filesystem-helper preparation now uses the source WSL1/bubblewrap support check,
`linux_sandbox_arg0_override` and permission-profile argument lowering, specialized to the source
filesystem-helper call with no managed network. The launcher preserves the helper working root,
permission-policy cwd and sandbox override separately. MXC selection is rejected on non-Windows
hosts. The repository does not build or bundle `codex-linux-sandbox`; restricted Linux filesystem
operations remain unavailable unless the caller supplies a compatible external executable in
`codex_linux_sandbox_exe`. The existing bwrap entry point does not implement that CLI. Linux and
Windows `ra-exec` compilation is checked separately from native sandbox execution. Windows native
restricted-token/elevated/MXC backends remain unported and return an explicit error.

Rendezvous URLs selected by the source `role=harness` query rule are rejected before environment
registration or dialing; relay framing is not implemented. Direct JSON-RPC is not used as a fallback.
The hidden `test-api` facades expose the production algorithms to the external tests workspace.
Enabling `test-api`, including through feature unification or `--all-features`, does not change
ordinary client constructors: recovery remains 25 seconds. A feature-gated lazy-client constructor
accepts a recovery duration for source fixtures, and that value is owned by the resulting client.
WebSocket fixtures pass their 25ms heartbeat through the existing stream constructor parameter.
The unused axum server constructor, its message adapter, server-only heartbeat constant and direct
axum dependency are deferred with the server; ordinary client WebSockets retain the source's lack
of periodic server-side pings. Environment snapshot records have one definition each, with
feature-gated fixture construction/access instead of conditional copies. Passive selected-root
inspection is ported without starting an environment. Process execution, Noise registry recovery/backoff, server-side
file-handle registry and OTel propagation tests remain deferred with their implementations; the
implementation record lists every omitted source case rather than treating them as covered.


The native spawn ports also pass target-specific Clippy without changing the source error or
ownership contract. Linux uses explicit raw pointers and checked bounded conversions; Windows
retains native status/coordinate bit patterns, source command ownership and escaped diagnostics.
Allowances for retained, uncalled source APIs are attached to the particular field, type,
implementation or function; the port no longer suppresses dead code for entire modules. The
unused filesystem-helper `seatbelt_network_policy.sbpl` is removed: the fixed restricted helper
continues to use the same empty dynamic network-policy fragment as upstream's no-proxy call.

## Contextual hook history and structured selections

`MessageRole::Developer` preserves application instructions in conversation history. OpenAI Responses
and first-party Chat Completions send `developer`. Compatible Chat endpoints declare support with
`ProviderQuirks::with_developer_role`; undeclared endpoints lower it to `system`. Anthropic lowers
these messages to user text at the adapter boundary, while stored history retains Developer.

Opt-in `UserHook`s can append messages through `UserHookContext::context_output`. Hosts can share the
same `HookContextQueue` through `ToolServices::with_hook_context`. Context is committed after the
complete tool batch, before the next model request, without user-input guardrails, prompt hooks or
input contributors. The default `UserHook::bind_context` method lets an adapter bind background
results before an event executes. Child runs receive independent destinations. A closed queue
returns ownership of rejected messages so a host can retain them for its next turn.

`HookDecision::UpdateInput` applies only to PreToolUse and replaces native execution arguments before
decoding, permissions, approval and input guardrails. The original model call remains unchanged in
history. Approval records retain the effective arguments, and recovery does not repeat PreToolUse.
PostToolUse accepts `Deny` for an error result and `ReplaceOutput` for successful replacement text.
Complete original output remains available to host readers through `ToolOutput::blocks` and
`as_text`; providers use `model_blocks`. Ordinary SDK lifecycle observers remain observational.

Thread owners emit initial SessionStart, initial UserPromptSubmit and SessionEnd. The runtime emits
UserPromptSubmit for steered input and SessionStart after successful compaction with an identified
session owner, for root runs only; a child run (agent-as-tool or spawned agent) that compacts does not
re-run the parent session's SessionStart hooks. A session/prompt hook can return
`Deny` to stop accepting that submission; the rejected prompt is not recorded or sampled, while
context remains durable. At Stop/SubagentStop, `Deny` ends processing and prevents late queued input
from triggering another model request. Already accepted late input is inspected and retained with
its contributions before closing; new pushes are refused for the host to submit as a new turn.
Stop continuation is projected as a `HookPrompt` item with handler-run
attribution. Developer context remains hidden from the user-message projection.

RunState schema 17 introduced `pending_hook_context`, retained during approval and cancellation
recovery. Schema 18 additionally preserves background follow-up intent; see the review corrections
below.
ToolOutput schema 4 adds `original_blocks`: serialized `blocks` contain the replacement, so a reader
that ignores the new field still receives filtered content. Projections cannot overwrite a hook
replacement. Existing versions remain readable by this build. `ContentBlock` adds tagged `skill`
and `mention` selections, persisted with the original user message and omitted from all provider
content, including selection-only messages. Existing message and individual content-block record
versions stay unchanged; older builds cannot interpret the new role and selection discriminators.
Use this build when resuming histories or checkpoints containing these additions.

For thread hosts, `RunRequest::with_recorded_input` also bounds newly accepted input sent to
contributors. Prior conversation history remains model-visible but cannot retrigger skill/plugin
injection. This applies even when no rollout recorder is installed.


## Context injection review corrections

Model-facing retention code must use `ToolOutput::model_content_blocks` for content-only previews
or `model_blocks` when metadata and locators are needed. `blocks` and `as_text` expose complete
host-visible original results and must not feed model previews. Old-result eviction now previews
only the hook replacement, including replacements longer than the default 500-character threshold.

`HookContextQueue::push` records synchronous context without requesting another model call.
Completed background work uses `push_background`; only that lane requests follow-up when a run
would otherwise conclude. This preserves SDK StopAtTools/StopOnFirstTool delivery. Both kinds of
context remain durable and bypass contributors and input guardrails.

The runtime emits `UserPromptSubmit` once for each message delivered from `PendingInput`, including
standalone Runner requests. SDK hosts should emit the event for their initial prompt only and must
remove any event dispatch they previously performed when enqueueing steer input. A delivered batch
with rejected prompts and no accepted prompt ends the turn without another sampling request, even
when tools just produced output. Mixed accepted/rejected batches continue for the accepted prompts.

`HookEvent::SessionStart` now carries `source: SessionStartSource`, with startup, resume, clear,
compact and fork variants. Callers constructing the event must supply this field; the existing
`resumed` flag remains available to legacy observers but is not the hook-selection source.
Although the event enum is non-exhaustive, adding a field still changes existing struct-variant
construction sites. `AgentThreadBuilder::with_session_start_source` preserves explicit clear/fork
origins after initial history selection. Protocol clear starts and both fork storage paths pass
these sources; resume continues to use Resume, including explicitly empty history.

Successful context compaction emits SessionStart with Compact before the next model request and
appends the hook's restored context to both that request and authoritative history. A rejection
stops sampling while retaining the compaction and hook context. AgentThread and ProductHookRuntime
supply the owner identity; standalone hosts can use `UserHooks::with_session_id` or a Session port.
A session identity is never inferred from the run ID.

The hook bridge retains native apply_patch argument shape when rewriting: freeform strings stay
strings and object calls replace their `patch` field. It does not replace a JSON call with a string.


RunState schema 18 adds `pending_hook_context_follow_up`. Background messages retain their sampling
intent across serialized approval recovery, while synchronous messages retain only their history
content. Queue drains transfer messages and the follow-up flag atomically, so a concurrent result
cannot lose its wakeup between a separate flag check and message drain. Older checkpoints default
this absent flag to false; older runtimes cannot honor the new follow-up marker. Resume schema 18
checkpoints with this build when background follow-up matters.


### Explicit product configuration construction

`ra_coding::config::{ConfigBuilder, ConfigOverrides, Config}` constructs the effective product
snapshot from the existing source stack and managed requirements. Harness provider selection is
resolved after managed selection and before the effective TOML provider; `Config::plugin_runtime_config`
retains that effective selection. The framework SDK's explicit model/provider/settings entry points
continue to operate independently of product-file discovery.

The snapshot retains 152 of the pinned Codex Config's 156 public fields. Four OpenAI account
identity/login-routing fields are excluded. The plugin-service backend URL is retained, including
local managed requirements and source diagnostics; cloud-managed layers retain the upstream
restriction against setting that URL. Runtime permissions, provider adapter/registry construction,
native MXC availability, proxy startup and SQLite quick-check lifecycle are separate consumers and
are not made operational merely by constructing this snapshot.

Product-specific environment names are `RA_SQLITE_HOME`, `RA_OSS_PORT` and `RA_OSS_BASE_URL`, alongside
the existing `RA_HOME`. They correspond to Codex's product-specific environment variables; this does
not add an environment configuration layer to the provider-neutral SDK.


Default workspace filesystem policies now protect `.rusty-agent` metadata alongside `.codex`,
`.git`, `.agents` and `.aws`. This covers both canonical profiles and legacy policy projection,
including first-time metadata creation in the workspace. Explicit metadata grants retain the
upstream override semantics. MCP OAuth credential storage also retains Codex's development-build
rule: Keyring/Auto resolve to File for package version `0.0.0`, while release builds preserve the
configured mode. The Config test inventory is recorded in
`tests/it-coding/UPSTREAM_CONFIG_TESTS.md`.

### Sampled input across approval recovery

RunState schema 19 adds optional `sampled_input`, retaining the latest actual model input when
Stop or SubagentStop hooks are installed. This is a Rust persistence adaptation of Codex's
`sampling_request_input`: a Rust run can pause for approval and conclude with a tool result in a
new run segment without another model call. Reconstructing authoritative history at that point
would undo context processors and filters. The saved projection is not reprocessed on recovery.
An empty array means the actual sampled input was empty; an absent field means no sampling input
was retained. A later model call replaces the retained input, or clears it when no stop hook is
installed. Older checkpoints lack the actual projection and retain the history reconstruction
fallback; their exact past sampling input cannot be recovered. Older runtimes preserve the new
field as unknown data but cannot honor it when invoking stop hooks.


### Selected execution environments and executor hook steps

Product-configured coding threads now consume `thread/start.environments`,
`thread/start.selectedCapabilityRoots`, and `turn/start.environments`. The supported execution
route is the registered local environment with the host's existing cwd and workspace roots;
remote routing, changing cwd/roots, and disabling the local tool surface remain explicit errors.
Omitted environments retain the loaded session's selection; cold resume and ordinary fork derive
new defaults from the current host instead of persisting or restoring environments. This differs
from Codex's history-cwd configuration loading: the local host currently has a fixed execution cwd
and cannot route execution through the historical cwd. Selected capability roots retain their
original environment and path meaning and are recorded at thread creation in `RolloutSessionMeta`,
including on fork. Empty roots add no product-runtime requirement when reloading on an ordinary
coding host. Neither `environments` nor `selectedCapabilityRoots` is added to thread settings
snapshots or `thread/settings/updated.threadSettings`. Older builds ignore the additional session
metadata and do not provide executor hook cleanup.

`RunConfig::with_step_execution_observer` is optional and defaults off for SDK runs. The coding
factory installs it to retain the selected immutable execution snapshot before compaction. The
callback receives the run context and cancellation scope without a persisted step number; approval
settlement alone keeps the original snapshot, and a new executing step publishes a new snapshot. It does not replace SDK LLM hooks or
move their lifecycle boundaries. Protocol factories can retain a `JsonRpcErrorObject` as a
framework error source to preserve a typed client-validation response across construction;
other factory failures keep their internal-error behavior.

### Product hook request fields and transcripts

`RunContext::resolved_model_name` is now populated in live, resumed and lifecycle contexts as well
as capability binding; callers that previously observed `None` outside binding may now receive the
resolved slug. Product-configured coding threads now populate hook model and permission-mode fields from the
hook's runtime context. Turn-scoped hooks retain the initial turn settings; tool hooks use their
captured step settings, including when approved calls resume. Network permission hooks retain the
review's model and approval policy. Existing standalone bridge callers keep their explicit session
values as a fallback when runtime metadata is absent.

`RolloutRecorder::local_path` defaults to `None`; custom local recorders may return their transcript
path. Recorder decorators should forward it to their underlying authoritative recorder. The runtime
materializes a known local transcript before returning its path, logs persistence failures while
still returning that path, and flushes before Interrupt and SessionEnd hooks. Non-local recorders
are not materialized for hook queries. The default protocol/product binding uses a weak thread
handle and queries on every dispatch. This adds no persistence requirement for non-local stores.

SubagentStop for an agent spawned through `AgentControl` reported `agent_transcript_path` as `null`
here; since spawned agents got rollouts of their own (see "Spawned agents are threads of their own"
under Unreleased), it reports the agent's own rollout, as Codex does, except in an ephemeral thread.
Its `transcript_path` is the parent thread's transcript, as in Codex.

### Installed plugin bundle synchronization

Hosts can attach an authoritative catalog with `PluginServices::with_installed_plugin_source`.
The host supplies installed metadata and bounded bundle downloads. Bundles use a constructor
and declare sharing with `InstalledPluginDiscoverability`. Workspace and Global use
`workspace-directory` and `openai-curated-remote` cache roots. `plugin/list` and `plugin/installed` start background
synchronization. `plugin/reconcile` runs the same operation and reports the categories affected
by installations, version changes, enablement changes, and removals. Reconcile returns an empty
report when the source is absent or plugins are disabled. The product uses the API-key target
and filters out Global catalog rows before validating the Workspace snapshot. Codex skips this
synchronization with API-key authentication and leaves existing Global caches alone. This product
synchronizes Workspace bundles from the host and removes cached Global bundles after a valid
snapshot because its runtime never loads them. Reconcile reports the removed bundle's capabilities
on the pass that removes it. An empty marketplace selection on `plugin/list` does not start a sync.

Freshly materialized, listed Workspace plugins can have their discovered hooks trusted by the
product config writer. Synchronization releases its bundle gate before queuing the write on
the app server's exclusive config queue. Direct service calls retain their config mutex.
Background synchronization publishes the source refresh before queuing hook trust, so loaded
threads can pick up skills and MCP while the config queue is busy. Explicit `plugin/reconcile`
waits for the trust attempt before responding. The write preserves existing hook enablement
and reloads loaded threads.
Unchanged bundles and enablement transitions never retry a failed automatic trust write. Hook
approval for installed plugins covers both the declaration and the bundle contents. Legacy
declaration-only approvals pin a shared content baseline on first successful verification.
Every execution verifies the current contents, and command and MCP hooks share their timeout
between verification and execution. Remote marketplace names are reserved for their cache scopes.

The source adapter replaces Codex account-backed catalog and download requests. It uses the
bundle's App declarations and keeps installed enablement in the service's own snapshot.
Workspace sharing catalogs and account-backed listings remain separate from this adapter.

### Thread-owned product configuration refresh

A coding thread built with product configuration and PluginServices now uses its own loaded
configuration for plugin mentions, the Host skill catalog, hooks, and its local MCP registry.
A successful `config/batchWrite` with `reloadUserConfig: true` reconciles loaded threads before
the response. A local plugin install also waits for reconciliation. MCP connection startup
continues in the background. The thread approval policy, models, and unrelated session
settings retain their existing owners. In particular, reload preserves the hooks feature gate, legacy notify, and
the original bypass-hook-trust value.

The thread builder retains its selected profile and applies the loaded thread's session overrides,
including CLI flags, before resolving the refreshed configuration. Reload merges the incoming
user layers for skills, plugins, and hooks with the retained layers. The ordinary MCP server map
and `mcp_oauth_credentials_store` honor those session overrides, and MCP feature values are
resolved from the merged layers. A change to the user-level store also takes effect on reload
when the session inherits that setting. Compatible MCP connections survive and the existing hook
refresh preserves running background handlers. Idle threads can run newly configured SessionEnd
hooks without a turn in between.

As in Codex, a reload whose MCP, plugin, or feature requirements changed first promotes the
policy: the thread takes the reloaded system, project, and managed layers with the new
requirements, keeps its session overrides and its previous user layers, and only then merges the
new user layers. Codex publishes the two steps separately and rebuilds its configuration in
between; here both steps are checked in order against one rebuilt snapshot and published in one
generation. A configuration that cannot be rebuilt leaves the previous snapshot in place. A
rebuilt configuration that cannot be merged with the thread's retained layers is rejected but
still publishes the new MCP, plugin, and feature requirements, keeping the previous user layers;
when the policy promotion itself is rejected, the reloaded server map is published too, so
servers the new requirements disallow stop. A later reload starts from that published policy.

A regular config write clears shared caches while loaded configurations retain their user
layers. Standalone skill and MCP consumers still use the latest service configuration, and
the explicitly supplied shared MCP runtime retains its host-owned lifecycle and global
protocol controls. The per-thread registry supplies model tools and hooks. New local MCP
features in this refresh are limited to the wiring already supported by that registry,
including the tool-list notification and tool approval controls, executor-routed servers, and
stored OAuth credentials. The EMA lifecycle is not ported.

Plugin invalidation rebuilds hooks and MCP from the loaded configuration. A user-configuration
reload reads the user layers explicitly. Marketplace add and remove refresh shared caches, and
an upgrade refreshes loaded sources when it updates an installed root. Refresh retries up to
four times when a newer generation wins publication. A reload that cannot rebuild its
configuration, or that exhausts its attempts, retains the last published configuration until
another reload is requested; a rejected merge publishes policy as described above.

Codex schedules MCP prewarm after publishing its session configuration. The local registry
publishes configuration and server registrations in one generation and reuses its existing
startup path. Turn activation still checks hook sources for external installation-version
changes. The Agents SDK tool and MCP lifecycle contracts are unchanged.

PostToolUse feedback that replaces a tool's output is cut to that tool's budget, with Codex's 20%
serialization allowance: an MCP tool's configured `output_token_limit`, otherwise the turn's
truncation policy (the model's policy, or `tool_output_token_limit` when set). This now covers every
tool, not only MCP tools, and applies on hosts without an MCP runtime. Each successful MCP invocation
hands the explicit limit captured by its immutable tool binding to its PostToolUse hook, keyed by run
and call IDs, in a table the thread's product hook runtime owns; threads without product hooks record
nothing. The hook consumes that entry, and when a turn ends the runtime drops any entry left by the
turn's root or nested runs. Later discovery or configuration replacement cannot change an executing
call's limit, and hooks never wait for, start or list an MCP server. The fallback policy is selected
from the session catalog using the active run's resolved model on each call, including per-turn model
overrides, matched as Codex matches model metadata: the longest catalog slug that prefixes the model,
then one retry without a `namespace/` segment. Model descriptors bundled with Codex are not ported, so
without `model_catalog_json` every model uses Codex's unknown-model budget of 10,000 bytes. This
product-layer
presentation happens before returning the hook replacement decision; the provider-neutral SDK
retains the original tool observation and does not acquire Codex-specific history-envelope fields.

### MCP product hook payloads and selected tool identity

MCP product hooks use the jointly allocated Codex canonical `mcp__server__tool` identity in all
three model-facing naming modes. Python's Original/ServerPrefixed model names and the optional
Namespaced model surface are unchanged. The prepared MCP executable retains the canonical name,
including Codex sanitization and collision suffixes; the adapter does not infer MCP from a bare
name or a mutable discovery cache. MCP tools named like built-ins keep MCP inputs and rewrites.

Hook-name lookup is keyed by catalog index and original tool name. Missing allocation is an explicit
configuration error instead of silently removing the model tool. Python naming modes allow distinct
catalog instances with the same server name; only hook allocation adds their catalog indexes to the
existing namespace hash identity when necessary. This keeps their hooks distinct and retains both
prepared tools, while preserving Python model names and the Namespaced duplicate-server rejection.
Codex has no duplicate-server-name configuration, so this is an adapter representation of the
Python-supported recipient identity, using the existing Codex collision allocator.

`ToolHookData` can borrow the executable actually selected by dispatch. Its existing constructor
still works without a tool; runtime dispatch supplies it through `with_tool`. `Tool` now explicitly
inherits `Any`, which is already implemented automatically for every type satisfying its existing
static lifetime. The product adapter inspects its own wrapper type; no provider-specific fields or
semantics are added to the neutral hook data. This borrows the source handler's captured identity
across Rust's trait-object boundary, rather than exposing Codex wire data in the core. Python SDK
RunHooks/AgentHooks and their success/error lifecycle remain unchanged.

`McpTool::invoke_raw` exposes the protocol result on the same immutable recipient, arguments and
request metadata path as `invoke`; `invoke` still applies the unchanged framework result mapping.
The coding adapter retains CallToolResult, effective arguments and the tool's captured output limit
under `(RunId, CallId)` in the thread hook runtime. PostToolUse consumes that record once, skips
product dispatch for `isError: true`, and otherwise serializes the complete protocol result,
including structuredContent and `_meta`. Error content remains model-visible under the framework's
mapping. Turn completion/abort clears residual root and nested records; threads without product
hooks retain none. This ports Codex's handler-owned McpToolOutput without changing neutral ToolOutput
or making MCP errors into SDK invocation exceptions.

### Exec product hook completion and raw output

The coding product treats `write_stdin` as transport for an existing command: it emits no
PreToolUse, and emits Bash PostToolUse only on the delivery that first observes complete output.
The payload uses the original exec call ID and command, with that delivery's arrival-ordered raw
output (including newlines and empty output) under Codex's three-branch truncation policy. Equal
requested/model byte budgets select the model policy. SDK tool lifecycle hooks still run per call.
Dynamic tools sharing an exec tool's name retain their ordinary identity; selected Rust tool
instances determine product exec handling. Manually constructed ToolHookData without an executable
keeps the legacy name-based compatibility path.

`ProcessManager::execute_observed` opts into a third head/tail byte buffer. Ordinary execution
allocates no arrival buffer. Both projections are written under the session lock; interactive
positions sum to the merged position. Retained bytes and omission-marker bytes are joined before
UTF-8 decoding. `InteractionGuard::deliver` atomically reads both streams, advances delivery
positions and claims completion while retaining the session Arc, even after registry removal.
Synchronous observed execution also retains that Arc through claim. Cancellation after claim need
not run the hook; there is no persistent delivery protocol. The existing ExecRequest wire shape,
approval resume state, Completed variant, per-stream reads and model output remain unchanged.

`ExecCompletionObserver` is optional for SDK callers. Exec capture is selected at execution time,
including approval resume, by `wants_completion` (default true). Poll notification opt-out still
consumes completion and advances output; reenabling never replays it. Uncaptured sessions also
consume completion without notification. Retries report only the final effective result; network
rejection replacing a result reports none. Thread-owned ToolHookResults now holds both MCP and
exec records with the same run/call ownership and turn cleanup.

The default coding product installs this observer for every exec invocation, even without configured
user hook handlers, so every such session preallocates one extra effective `max_capture_bytes`
buffer. ProcessManager defaults to 1 MiB, but ExecCommandLimits tightens the default product to
100 KiB: product capture grows from 200 KiB to 300 KiB per session. This corrects the design's earlier
1 MiB product-memory estimate; neither ceiling changed. Registered deviations remain: local omission
marker spelling (`... [omitted N bytes] ...`), retained completed sessions accepting later polls,
no max_output_tokens input and no PTY. PermissionRequest stdin payload parity is a separate pending
acceptance item.

### Permission hooks for approvals asked during a call

A tool that asks for approval from inside its invocation (`ToolApprovalRequest`) now has that
request put to PermissionRequest hooks before the host is asked, as Codex's `request_approval`
asks hooks before any reviewer. A grant continues the invocation with the kept state as an
approved continuation, without recording an approval or caching anything; a denial refuses the
call with the hook's message (`hook.permission_request`) and closes the started invocation; no
decision leaves the approval for the host as before. Every such request inside one invocation is
asked; the runtime adds no limit of its own. `ToolHookData::approval_state()` carries the state the
tool kept, `None` for permission requests made before the call starts.

In the coding product this covers the retry outside a refusing sandbox, asked under the run id
`{call_id}:retry`, and product MCP approvals, which now reach hooks before any elicitation. Exec
permission requests carry the model's `justification` as `description` whenever it is a string,
an empty one included. MCP hook input keeps the call's arguments unchanged: a blank argument string
is already `{}` and JSON `null` stays `null`. A denied MCP call reads as the error result Codex
builds from the hook's message; the `Wall time` header and MCP item projection remain separate,
pre-existing differences of the MCP output path.

### `exec_command` arguments follow Codex's `ExecCommandArgs`

`exec_command` is now declared `strict: false`, as Codex declares it, and decodes its arguments
the way Codex's `ExecCommandArgs` does: only `cmd` is required, every optional argument may be
omitted, and arguments the tool does not read are ignored instead of refused. A call that omits
`justification` therefore reaches its approval, where its PermissionRequest carries no
`description`. `tty` defaults to `false` and `yield_time_ms` to the host's configured default; both
refuse an explicit `null`, as Codex's non-optional fields do, and are advertised as plain boolean and
integer. Other optional arguments still take `null` as their absent value. The advertised object
stays closed (`additionalProperties: false`), as Codex's declaration is: the model is told which
fields exist, while a call that sends others anyway still runs. This applies to the plain, policy
and additional-permissions forms alike and changes the advertised tool schema
(`TOOL_SCHEMA_REVISION` 12).

Arguments a form does not offer are left to the host policy, as Codex leaves them to its handler:
the coding product refuses `additional_permissions` with Codex's messages while
`exec_permission_approvals` is off. A tool built without any policy has nothing to honor them with
and ignores them. Remaining differences: malformed arguments are reported with this crate's
`Invalid arguments` diagnostic rather than Codex's `failed to parse function arguments`, and with
the feature off a `sandbox_permissions` of `with_additional_permissions` is refused as an
unadvertised value before the policy sees it.

### MCP server authentication status and OAuth credential storage

`mcpServerStatus/list` now reports each product MCP server's `authStatus` instead of a fixed
`"unsupported"`. The values follow Codex: `unknown`, `unsupported`, `notLoggedIn`, `bearerToken`
and `oAuth`. Stdio and disabled servers report `unsupported`; a `bearer_token_env_var` or a
configured `Authorization` header reports `bearerToken`; usable stored OAuth credentials report
`oAuth`, and stored credentials that are expired and cannot refresh report `notLoggedIn`.
Otherwise the listing performs OAuth metadata discovery through the server's own route (local
route pool or owning executor) with Codex's timeouts: a server that publishes OAuth metadata
reports `notLoggedIn`, one that does not reports `unsupported`, and a discovery failure reports
`unknown`. A configured server whose executor is missing stays visible with failed runtime
status and `unknown` authentication status. If a reconnect invalidates an enabled HTTP server's
status probe during listing, that listing reports `unknown`. Disabled servers report
`unsupported` without discovery. Status reads wait for credential-store locks on Tokio's blocking
pool. Discovery logs omit raw URLs and upstream error details. The scoped RMCP log suppression
also covers HTTP transport warnings emitted during discovery.
HTTP headers helpers are local-only and status queries never execute them. For local servers with
a helper, existing credentials can determine the status. An inconclusive check or a remote
declaration rejected for configuring a helper reports `unknown`.
Enterprise-managed (`ema_auth`) servers report
`notLoggedIn` once registered, because the account that Codex scopes those credentials to does
not exist here; without a registration they report `unsupported`.

MCP OAuth credentials are read with Codex's store policy (`mcp_oauth_credentials_store`:
`auto`, `file` or `keyring`) and keyring backend (`secret_auth_storage` selects the encrypted
secrets file). Codex resolves the credential directory from the process-wide `CODEX_HOME`; here
it is the configured product home, so `.credentials.json`, `mcp-oauth-locks/` and
`secrets/mcp_oauth.age` live beside the rest of that home's state. Direct keyring entries use the
service name `Rusty Agent MCP Credentials`. Interactive login is not part of this change.

`PluginRuntimeConfig` gains the public field `mcp_oauth_credentials_store_mode`; code that builds
it with a struct literal must set it, normally from `Config::plugin_runtime_config()`.
`ra_config::AuthKeyringBackendKind` and `Config::auth_keyring_backend_kind()` are new.
`ra_executor` gains the `HttpClient` capability trait, a local `RouteAwareHttpClient` and
`Environment::get_http_client()`, as in Codex's exec-server; `HttpResponseBodyStream` can now
also carry a local response body.

### MCP servers connect with stored OAuth credentials

A product HTTP MCP server with `auth = "oauth"` (the default) and no `bearer_token_env_var` or
effective `Authorization` header now connects with its stored OAuth credentials, as in Codex. The
first connection that finds credentials pins its store for later reconnects. Each connection
resolves the issuer's metadata through the server's own route (local route pool or owning
executor) and rejects refresh credentials bound to a different or missing issuer. When the server
publishes no OAuth metadata, the stored access token is sent as a static bearer. The token goes on
every POST, GET and DELETE, including the cleanup of a failed initialization. Before each request,
a token within 30 seconds of expiry is refreshed under the per-credential lock, and the result is
persisted to the pinned store before use. A challenge to a sent token triggers one refresh and one
retry. The Legacy owner runs the challenge refresh under the same per-credential lock as
proactive refresh and saves the result before the retry. With the
`mcp_oauth_refresh_coordination` feature, RMCP refreshes through the pinned store instead.
Both challenge refresh paths finish writing back in an owned task if the MCP request is cancelled.
For local servers, OAuth discovery and token requests at the resource origin use the active
headers helper and share its header cache with MCP requests.
Executor servers use the credential named for their environment (`executor:…`), never a local
server's credential.

A startup that fails because the server requires authentication now reports the connection status
`authenticationRequired` instead of `failed`. When the stored credentials were rejected, the
startup notification carries `failureReason: "reauthenticationRequired"` and the error reads
`The <name> MCP server requires OAuth reauthentication. Use your client's MCP OAuth sign-in flow.`
Without stored credentials the error reads `… is not logged in. …`. Codex suggests
`codex mcp login` for local servers; this product has no CLI login. A refresh failure while the
access token is still valid remains an ordinary, retryable `failed` startup. After a rejected
login, `mcpServerStatus/list` reports `notLoggedIn` instead of `oAuth`. Connections managing stored
OAuth credentials stay out of the shared startup tool catalog. A contended store read preserves the
previous connection's OAuth state during reload and cannot authorize catalog sharing. A reload
keeps a connection whose own refresh changed the store, and reconnects after a new login replaces
the credentials. Runtime-disabled servers stay disabled across reloads. The
store policy, refresh mode, and configured OAuth client ID and secret are part of the connection
identity; callback settings are not.

The HTTP transport also returns structured challenges for every client: a 401 with
`WWW-Authenticate` and a 403 Bearer `insufficient_scope` challenge are classified through
`ra_mcp::client::http::McpHttpAuthFailure` in the error's source chain. A 401 without a challenge
remains an ordinary status failure. Unlike Codex, the SDK error keeps only the challenge schemes
and the required scope, because RMCP logs fatal transport errors with their full Debug output.
A non-2xx JSON-RPC error body remains a protocol answer unless an OAuth token was sent.

The framework adds `McpHttpParams::with_oauth` (feature `oauth`). It corresponds to passing the
MCP SDK's OAuth `httpx.Auth` provider in Python. The callback runs at each connection and returns
an `McpHttpOAuthConnection` that wraps an RMCP `AuthorizationManager`, or a static access token.
The callback receives a same-origin exchange when a headers helper is configured. Optional
`McpHttpOAuthHooks` prepare credentials before protocol requests and can own challenge refreshes.
The transport waits for a successful credential write before sending a refreshed token. Explicit
credentials take precedence and skip the callback. The native client runs preparation inside each
request's deadline. The refresh and its write-back finish in an owned task.

### MCP OAuth login

The app server adds Codex's `mcpServer/oauth/login` request and `mcpServer/oauthLogin/completed`
notification. A login is resolved against the effective server of the thread named by `threadId`.
Without one, as in Codex, the product's plugin management reloads the global (non-project)
configuration and resolves the server there; a host without plugin management uses its installed
MCP runtime instead. A server routed to an executor environment is reached through the executor
environment manager the plugin services share with their threads. The response carries the authorization URL and a
`loginId`; requests for the same server name run in order (Codex's `McpOauth` scope). The login
binds a loopback callback (`mcp_oauth_callback_port` / `mcp_oauth_callback_url`, per-server
`oauth.callback_port` / `oauth.callback_url`), uses PKCE, validates authorization endpoints and the
RFC 9207 issuer before the token exchange, and saves the credentials under the credential name of
the server's environment. Scopes come from the request, then the configuration, then discovery.
Discovery, registration and token requests at the resource origin use the server's headers helper.
Servers disabled by managed requirements are refused before a helper runs. When the completion
notification reports success, the credentials have been saved and the MCP runtimes kept by the
plugin services (loaded threads and bound host runtimes) have been signalled to rebuild, as Codex
invalidates its runtimes before notifying; their reconnection with the new credentials may finish
after the notification. Configuration, plugin caches and `skills/changed` subscribers are not
touched. A host runtime without plugin services reconnects when the host asks.

As in Codex, before each model call a server whose startup failed for authentication is started
again when its stored credentials have changed since that attempt, for example after a login in
another process, and the call waits for that startup so the server's tools are available. The
server reconnects in place with the store in which the new credentials were found. As in Codex, a
connection that used the file store under `auto` policy, or found no credentials, follows the
store policy again and can move to the keyring; a connection that used the keyring only rereads
the keyring. The check only reads the store; the store switch and the reconnect happen together,
and only for the same failed attempt.

Threads built with plugin services share one executor environment manager with global MCP OAuth
logins, following Codex's process-wide manager. Installing the thread factory binds its final
product configuration, including `codex_self_exe`, `codex_linux_sandbox_exe`, and network routing.
The first thread or login that needs the manager builds it from that configuration. A failed
preparation can be retried by the next caller. Recreating the plugin services picks up edits to
`environments.toml`. `ThreadFactory::on_install` is called by `AppServer::with_thread_factory` and
has a default implementation for existing factories.

A pre-registered `oauth.client_id` (with optional `client_secret`) is used as in Codex. Otherwise
the client registers dynamically (DCR) as `Rusty Agent`. Codex prefers its own hosted Client ID
Metadata Document (CIMD) where an authorization server supports it; this product hosts no such
document, so `clientRegistration: "auto"` uses DCR only when discovered authorization metadata
advertises a registration endpoint. It does not use the default `/register` endpoint assumed for
servers that publish no metadata, which Codex would try; an explicit `"dcr"` request still does. A
server that supports only CIMD fails with an error naming CIMD, and `clientRegistration: "cimd"`
always fails, also for a server with a pre-registered `oauth.client_id`, which Codex would use
instead. Enterprise-managed (EMA) servers cannot log in.

`ra_protocol::server::McpRuntimeControl` gains `start_oauth_login`, whose default refuses the
request, and `McpOAuthLoginStart`. `ra_protocol::server::PluginManagement` gains
`start_mcp_oauth_login`, whose default leaves a global login to the installed runtime. `ra_mcp::client::http::McpHttpParams::oauth_exchange` (feature
`oauth`) exposes the headers-helper exchange outside a connection. `PluginRuntimeConfig` gains the
public fields `mcp_oauth_callback_port` and `mcp_oauth_callback_url`; struct literals must set
them, normally by building the value with `Config::plugin_runtime_config()`. This is a
source-breaking change for code that builds the struct literally; the public-api gate does not
cover `ra-coding`. `ra_coding::mcp::oauth` gains Codex's login entry points (`perform_oauth_login`, `_silent`,
`_return_url`, `_with_callback_input`) with an explicit product home, and its login helpers.

### Skill watching, install-time MCP OAuth and `skills/list` refresh

A new crate, `ra-file-watcher`, ports Codex's `file-watcher`: path registrations held by
`WatchRegistration` guards, throttled event receivers, and fallback to the nearest existing
ancestor of a path that does not exist yet. Its test-only surface is behind the `test-api` feature.

As in Codex, loaded threads watch user and project skill roots from their local environment.
Plugin roots use plugin lifecycle invalidation. A thread on a remote or unknown environment
watches nothing. Runtime roots set through `skills/extraRoots/set` are watched as they are set.
When a watched root changes, the skill cache is cleared and clients receive `skills/changed`.
Changes confined to the system skill cache do not notify. The watcher throttles events to one batch
every 10 seconds, as in Codex. It starts with the first registration, not at server start, and
stops when the plugin services are dropped, because the server has no explicit shutdown hook.
`PluginServices::set_skills_watch_throttle_for_test` (feature `test-api`) shortens the interval.

`plugin/install` now starts OAuth logins for the newly installed plugin's MCP servers, as Codex's
`start_plugin_mcp_oauth_logins` does. Plugin requirements are applied first. Servers that are
disabled, enterprise-managed, or not local are skipped. Discovery uses the server's HTTP client and
headers helper, with Codex's local timeout. A login that is refused with the requested scopes is
retried once without them. When the login succeeds, MCP runtimes are invalidated. Each finished
login started by the app server waits for output capacity to send
`mcpServer/oauthLogin/completed` with `threadId` and `loginId` null. The
install reloads configuration before starting logins; if the reload fails, the previous
configuration is used.

`skills/list` with `forceReload` also clears the plugin cache (including featured plugin IDs), so
roots contributed by a changed plugin manifest are re-read. Each cwd is read through the default
environment's filesystem.

Host-only skill catalogs in loaded coding threads enter model history as developer messages.
A changed catalog appends one message and leaves earlier catalog messages in place. As in Codex,
a change found when a turn starts is recorded before the turn's prompt: the app server records it
in the idle thread's history before submitting the turn. A change found between model calls is
recorded by the catalog's context processor at the end of history. Both compare the catalog
message retained in model-visible history, which adapts Codex's world-state snapshot. A turn that
overrides the model renders at turn start with the previous model's budget; its first model call
records any difference. Codex's Host skills update notices are ported: an emptied catalog is
announced as having no Host skills, and a catalog hidden by `include_instructions = false` is
announced as not listed automatically. Codex's omitted-skills notice is ported too; a Host-only
catalog cut entirely by the budget still renders its empty Core listing, as in Codex.

`mcpServerStatus/list` reloads global or thread config and uses a request-owned connection set
to discover current information. The thread's published connection status is reported only for a
server whose published connection identity and enablement match the requested configuration, as
Codex compares the published server with the requested one. Failing to close the request-owned
connections is logged and does not fail the listing. Named thread queries do not first apply a
pending refresh as Codex's `refresh_mcp_if_dirty` does: Rusty Agent has no dirty flag, and
configuration changes reach the thread through its refresh subscriptions. Named thread queries reuse their published connection. Thread-wide
queries reapply current host configuration and requirements to the executor's last resolved
declarations and reuse matching executor connections. Executor discovery stays with the thread's
refresh path, so a status request cannot make a recovering executor block unrelated turns.
Standalone servers configured with only an MCP control continue to report their live inventory,
including runtime toggles and retries.

`ra_protocol::server` exposes `PluginInstallNotifications` for install-time OAuth completions.
`PluginManagement` gains defaulted `subscribe_skills_changes`, `install_with_notifications`
and `discover_mcp_status`; `ThreadProductRuntime` gains defaulted `discover_mcp_status`.
`SkillsNsCapability::with_catalog_history` selects history delivery, and
`SkillsNsCapability::catalog_history_update` renders the update a host records before a turn's
prompt. `SkillsNsCapability::without_catalog_instructions` and
`SkillCatalogPromptConfig::with_include_instructions` carry Codex's `skills.include_instructions`.
The app server does not apply `[skills]` settings from `config.toml` to the host's catalog
configuration; an embedding host sets them through `SkillCatalogPromptConfig`.

# Fixed upstream command-hook output schemas

Copied unchanged from openai/codex at 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052,
`codex-rs/hooks/schema/generated/*.output.schema.json` (Apache-2.0).
These eleven output fixtures verify the complete output wire records consumed by the parser.
Input schemas are not duplicated here; the crate's generated set lives in
`crates/ra-hooks/src/schema/generated`, and execution and discovery are covered by `engine.rs`,
`command_runner.rs` and `mcp_runner.rs` in this test host.
Do not regenerate these expected values from the local implementation to make a test pass.

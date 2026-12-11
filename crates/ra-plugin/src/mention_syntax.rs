// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Sigils for tool and plugin mentions in plaintext.

/// Default plaintext sigil for tools.
pub const TOOL_MENTION_SIGIL: char = '$';

/// Plugins use `@` in linked plaintext.
pub const PLUGIN_TEXT_MENTION_SIGIL: char = '@';

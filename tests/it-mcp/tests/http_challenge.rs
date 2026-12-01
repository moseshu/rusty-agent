// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Bearer insufficient-scope challenge parsing, ported from the source's `www_authenticate_tests`.

use pretty_assertions::assert_eq;
use ra_mcp::client::http::insufficient_scope_for_test as parse;

#[test]
fn extracts_scope_from_bearer_insufficient_scope_challenges() {
    let cases = [
        (
            r#"Bearer error="insufficient_scope", scope="files:read files:write""#,
            "files:read files:write",
        ),
        (
            r#"Bearer error="insufficient_scope", ScOpE = "files:read""#,
            "files:read",
        ),
        (
            r#"Bearer scope="read:data", error="insufficient_scope""#,
            "read:data",
        ),
        (r#"Bearer error="insufficient_scope", scope=read"#, "read"),
        (
            r#"Bearer error="insufficient_scope", scope="files:read\ files:write""#,
            "files:read files:write",
        ),
        (
            r#"Bearer error="insufficient_scope", error_description="request scope=admin, not \"root\"", scope="files:read""#,
            "files:read",
        ),
        (
            r#"Basic realm="example", Bearer error="insufficient_scope", scope="files:read""#,
            "files:read",
        ),
        (
            r#"Newauth scope="wrong", Bearer error="insufficient_scope", scope="files:read""#,
            "files:read",
        ),
    ];

    for (header, expected_scope) in cases {
        assert_eq!(
            parse(&[header]),
            Some(Some(expected_scope.to_string())),
            "header: {header}"
        );
    }
}

#[test]
fn does_not_treat_other_bearer_errors_as_insufficient_scope() {
    assert_eq!(
        parse(&[r#"Bearer error="invalid_token", scope="files:read""#]),
        None
    );
}

#[test]
fn rejects_invalid_or_ambiguous_scope_parameters() {
    let cases = [
        r#"Bearer error="insufficient_scope", scope="#,
        r#"Bearer error="insufficient_scope", scope="read\"write""#,
        r#"Bearer error="insufficient_scope", scope="read\\write""#,
        r#"Bearer error="insufficient_scope", scope="read  write""#,
        r#"Bearer error="insufficient_scope", scope=read:data"#,
        r#"Bearer error="insufficient_scope", scope=files:read files:write"#,
        r#"Bearer error="insufficient_scope", scope=read=value"#,
        r#"Bearer error="insufficient_scope", scope="read", scope="write""#,
    ];

    for header in cases {
        assert_eq!(parse(&[header]), Some(None), "header: {header}");
    }
}

#[test]
fn ignores_scope_text_outside_a_scope_parameter() {
    let cases = [
        r#"Bearer error_description="request scope=admin""#,
        r#"Bearer resource_scope="admin""#,
        r#"Bearer "scope=admin""#,
        r#"Bearer error_description="unterminated scope=admin"#,
    ];

    for header in cases {
        assert_eq!(parse(&[header]), None, "header: {header}");
    }
}

#[test]
fn selects_bearer_challenge_from_a_later_www_authenticate_field_value() {
    assert_eq!(
        parse(&[
            r#"Basic realm="example""#,
            r#"Bearer error="insufficient_scope", scope="files:read""#,
        ]),
        Some(Some("files:read".to_string()))
    );
}

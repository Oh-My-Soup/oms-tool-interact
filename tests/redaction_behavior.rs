//! Behavior-named regression tests for [`oms_tool_interact::TextRedactor`] and
//! [`oms_tool_interact::scrub_generic_secret_patterns`].

use oms_tool_interact::{TextRedactor, scrub_generic_secret_patterns};

#[test]
fn redaction_scrubs_unquoted_sensitive_assignments_followed_by_multibyte_utf8() {
    let cases = [
        ("token=secret — done", "token=[REDACTED] — done", "secret"),
        (
            "api_key=fake_key_12 — ok",
            "api_key=[REDACTED] — ok",
            "fake_key_12",
        ),
        (
            "password=pässword1234",
            "password=[REDACTED]",
            "pässword1234",
        ),
        (
            "OPENAI_API_KEY=secret1234 — ok",
            "OPENAI_API_KEY=[REDACTED] — ok",
            "secret1234",
        ),
        (
            "secret=café_val_99 — ok",
            "secret=[REDACTED] — ok",
            "café_val_99",
        ),
        (
            "servicePassword=my_pässword99 — ok",
            "servicePassword=[REDACTED] — ok",
            "my_pässword99",
        ),
        (
            "token=val12345 🎉 done",
            "token=[REDACTED] 🎉 done",
            "val12345",
        ),
        (
            "api_key=fake_val_12 “quoted”",
            "api_key=[REDACTED] “quoted”",
            "fake_val_12",
        ),
        ("passwd=élan1234", "passwd=[REDACTED]", "élan1234"),
    ];

    let redactor = TextRedactor::new();
    for (input, expected, leaked) in cases {
        let scrubbed = scrub_generic_secret_patterns(input);
        assert_eq!(scrubbed, expected, "input: {input}");
        assert!(!scrubbed.contains(leaked), "leaked secret for: {input}");
        assert_eq!(redactor.redact(input), expected, "redactor input: {input}");
        assert_eq!(scrub_generic_secret_patterns(&scrubbed), scrubbed);
    }
}

#[test]
fn redaction_scrubs_unquoted_bearer_and_basic_credentials_behind_non_authorization_keys() {
    let cases = [
        (
            "X-Auth-Token: Bearer fake_bearer_token_12345",
            "X-Auth-Token: [REDACTED]",
            "fake_bearer_token_12345",
        ),
        (
            "token=Basic ZmFrZTpzZWNyZXQ=",
            "token=[REDACTED]",
            "ZmFrZTpzZWNyZXQ=",
        ),
        (
            "X-Access-Token: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig",
            "X-Access-Token: [REDACTED]",
            "eyJhbGciOiJIUzI1NiJ9",
        ),
        (
            "bearer_token=Bearer fake_bearer_987654, ok=true",
            "bearer_token=[REDACTED], ok=true",
            "fake_bearer_987654",
        ),
        (
            "access_token: bearer\tfake_tab_token_54321",
            "access_token: [REDACTED]",
            "fake_tab_token_54321",
        ),
        (
            "auth_token=Bearer fake_auth_tok_11111 — done",
            "auth_token=[REDACTED] — done",
            "fake_auth_tok_11111",
        ),
        (
            "session_token=Basic ZmFrZTpzZWNyZXQ= — ok",
            "session_token=[REDACTED] — ok",
            "ZmFrZTpzZWNyZXQ=",
        ),
        (
            "refresh_token: Bearer fake_refresh_22222\nNext: ok",
            "refresh_token: [REDACTED]\nNext: ok",
            "fake_refresh_22222",
        ),
        (
            r#"X-Auth-Token: Bearer "fake_quoted_bearer_33333""#,
            "X-Auth-Token: [REDACTED]",
            "fake_quoted_bearer_33333",
        ),
        (
            r#"X-Auth-Token: Bearer \"fake_escaped_bearer_44444\""#,
            "X-Auth-Token: [REDACTED]",
            "fake_escaped_bearer_44444",
        ),
        (
            "token=Basic user:pass1234",
            "token=[REDACTED]",
            "user:pass1234",
        ),
        (
            "X-Auth-Token: Bearer pässword1234",
            "X-Auth-Token: [REDACTED]",
            "pässword1234",
        ),
        (
            "X-Auth-Token: Bearer abcd",
            "X-Auth-Token: [REDACTED]",
            "abcd",
        ),
        (
            r#"{"msg": "X-Auth-Token: Bearer fake_json_embedded_55555"}"#,
            r#"{"msg": "X-Auth-Token: [REDACTED]"}"#,
            "fake_json_embedded_55555",
        ),
        (
            "X-Auth-Token: Bearer [REDACTED], ok=true",
            "X-Auth-Token: [REDACTED], ok=true",
            "Bearer",
        ),
    ];

    let redactor = TextRedactor::new();
    for (input, expected, leaked) in cases {
        let scrubbed = scrub_generic_secret_patterns(input);
        assert_eq!(scrubbed, expected, "input: {input}");
        assert!(!scrubbed.contains(leaked), "leaked secret for: {input}");
        assert_eq!(redactor.redact(input), expected, "redactor input: {input}");
        assert_eq!(scrub_generic_secret_patterns(&scrubbed), scrubbed);
    }

    // Trailing newline after a bare scheme name must not swallow the following header line.
    assert_eq!(
        scrub_generic_secret_patterns("X-Auth-Token: Bearer\nNext: ok"),
        "X-Auth-Token: [REDACTED]\nNext: ok"
    );
    assert_eq!(
        scrub_generic_secret_patterns("X-Auth-Token: Bearer \nNext: ok"),
        "X-Auth-Token: [REDACTED] \nNext: ok"
    );
}

#[test]
fn redaction_merges_registered_literals_with_generic_patterns_without_leaking_suffixes() {
    let literal = "sharedlit1";
    let key_literal = "my_secret_key";
    let redactor = TextRedactor::new()
        .with_literal(literal)
        .with_literal(key_literal);

    let cases = [
        // (a) Registered literal matches prefix of sensitive assignment, Authorization, or Bearer/Basic.
        (
            format!("api_key={literal}-live-987654321"),
            "api_key=[REDACTED]",
            "live-987654321",
        ),
        (
            format!("password=\"{literal}-admin-2026\""),
            "password=\"[REDACTED]\"",
            "admin-2026",
        ),
        (
            format!(r#"{{\"password\": \"{literal}-escaped-2026\"}}"#),
            r#"{\"password\": \"[REDACTED]\"}"#,
            "escaped-2026",
        ),
        (
            format!("Authorization: {literal}-full-token\nNext: ok"),
            "Authorization: [REDACTED]\nNext: ok",
            "full-token",
        ),
        (
            format!("Proxy-Authorization: Bearer {literal}.eyJpayload.sig12345"),
            "Proxy-Authorization: [REDACTED]",
            "eyJpayload",
        ),
        (
            format!("Bearer {literal}.eyJpayload.sig12345"),
            "Bearer [REDACTED]",
            "sig12345",
        ),
        (
            format!("Basic \"{literal}:supersecret2026\""),
            "Basic \"[REDACTED]\"",
            "supersecret2026",
        ),
        // (b) Registered literal matches middle substring of unquoted assignment or auth header.
        (
            format!("token=pre-{literal}-tail-9999, ok=true"),
            "token=[REDACTED], ok=true",
            "tail-9999",
        ),
        (
            format!("X-Auth-Token: Bearer pre-{literal}-tail-9999 — done"),
            "X-Auth-Token: [REDACTED] — done",
            "tail-9999",
        ),
        (
            format!("Authorization: Custom pre-{literal}-tail-8888"),
            "Authorization: [REDACTED]",
            "tail-8888",
        ),
        // (c) Registered literal matches substring inside known API/cloud token prefix.
        (
            format!("sk-proj-{literal}-9876543210abcdef"),
            "[REDACTED]",
            "9876543210abcdef",
        ),
        (
            format!("ghp_{literal}9876543210"),
            "[REDACTED]",
            "9876543210",
        ),
        (format!("AKIA{literal}12345678"), "[REDACTED]", "12345678"),
        // Literal matching key name must not blind generic value detection.
        (
            format!("{key_literal}=actual_secret_val_4321"),
            "[REDACTED]=[REDACTED]",
            "actual_secret_val_4321",
        ),
    ];

    for (input, expected, leaked_suffix) in cases {
        let scrubbed = redactor.redact(&input);
        assert_eq!(scrubbed, expected, "input: {input}");
        assert!(
            !scrubbed.contains(literal),
            "leaked registered literal for: {input}"
        );
        assert!(
            !scrubbed.contains(leaked_suffix),
            "leaked unredacted suffix `{leaked_suffix}` for: {input}"
        );
        assert!(
            !scrubbed.contains("]]"),
            "left stray closing bracket for: {input} -> {scrubbed}"
        );
        assert_eq!(
            redactor.redact(&scrubbed),
            scrubbed,
            "redaction must be idempotent for: {scrubbed}"
        );
    }

    // Generic scrubbing alone must also consume suffixes appended after an existing [REDACTED]
    // marker while remaining idempotent on already-redacted values.
    let pre_redacted_cases = [
        ("api_key=[REDACTED]-live-987654321", "api_key=[REDACTED]"),
        (
            "password=\"[REDACTED]-admin-2026\"",
            "password=\"[REDACTED]\"",
        ),
        (
            "Authorization: [REDACTED]-full-token",
            "Authorization: [REDACTED]",
        ),
        ("Bearer [REDACTED].eyJpayload.sig12345", "Bearer [REDACTED]"),
    ];
    for (input, expected) in pre_redacted_cases {
        let scrubbed = scrub_generic_secret_patterns(input);
        assert_eq!(scrubbed, expected, "input: {input}");
        assert_eq!(scrub_generic_secret_patterns(&scrubbed), scrubbed);
    }
}

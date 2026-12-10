/// Secret redaction: strip API keys, passwords, tokens from code before sending to LLM.
/// Always-on — no opt-out.
use regex::Regex;
use std::sync::LazyLock;

/// What may precede key material on a line: a view's `N| ` line number or a
/// unified-diff prefix, then indentation.
const KEY_LINE_PREFIX: &str = r"(?:[ \t]*\d+\| ?|[+\- ])?[ \t]*";

static PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    vec![
        // Private key blocks
        (Regex::new(r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----").unwrap(),
         "[REDACTED PRIVATE KEY]"),
        // #787: half a key. A crop (a review line cap, a focused view, a
        // hunk boundary) can split a block, and the rule above needs both
        // markers. A BEGIN with no END, followed on the next line by key
        // material (a base64 run or a PEM header), is redacted to the end of
        // the text. A line may carry a view's `N| ` number or a diff prefix.
        (Regex::new(&format!(
            r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----[ \t]*\r?\n{KEY_LINE_PREFIX}(?:[A-Za-z0-9+/]{{16,}}|Proc-Type:).*\z"
        )).unwrap(),
         "[REDACTED PRIVATE KEY]"),
        // ... and an END with no BEGIN takes the contiguous base64 lines
        // directly above it: full-length ones, then the body's last line,
        // which is usually short (`...Q==`) and may be all a crop left.
        (Regex::new(&format!(
            r"(?m)(?:^{KEY_LINE_PREFIX}[A-Za-z0-9+/]{{16,}}={{0,2}}[ \t]*\r?\n)*^{KEY_LINE_PREFIX}[A-Za-z0-9+/]+={{0,2}}[ \t]*\r?\n{KEY_LINE_PREFIX}-----END [A-Z ]*PRIVATE KEY-----"
        )).unwrap(),
         "[REDACTED PRIVATE KEY]"),
        // AWS access key IDs (covers AKIA, ASIA, ABIA, ACCA, A3T*)
        (Regex::new(r"(?:A3T[A-Z0-9]|ABIA|ACCA|AKIA|ASIA)[0-9A-Z]{16}").unwrap(), "[REDACTED]"),
        // GitHub tokens (official format with underscore in charset)
        (Regex::new(r"(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9_]{36,}").unwrap(), "[REDACTED]"),
        // Slack tokens
        (Regex::new(r"xox[abposr]-(?:\d+-)+[a-z0-9]+").unwrap(), "[REDACTED]"),
        // Stripe keys
        (Regex::new(r"[rs]k_live_[0-9a-zA-Z]{24,}").unwrap(), "[REDACTED]"),
        // Twilio keys
        (Regex::new(r"(?:AC|SK)[a-z0-9]{32}").unwrap(), "[REDACTED]"),
        // Bearer tokens (JWT-like)
        // The optional `12| ` group is a line-number prefix (#652): when the
        // token sits on the line after `Bearer`, numbered input would put
        // the prefix between them and the token would escape the class.
        (Regex::new(r"Bearer\s+(?:\d+\|\s*)?[A-Za-z0-9\-._~+/]+=*").unwrap(), "Bearer [REDACTED]"),
        // Generic secret assignments: KEY="value", PASSWORD='value'
        // Only matches quoted string literals — two patterns for double and single quotes.
        //
        // Boundary class is `[^A-Za-z0-9]` (NOT `_` or `-`) so identifier
        // separators count as boundaries: `oauth` (no separator before `auth`)
        // does NOT match, but `MY_SECRET`, `GITHUB_TOKEN`, `DB-PASSWORD` do.
        //
        // The trailing `(?:[_-][A-Za-z0-9]+)*` allows the secret keyword to
        // be followed by additional `_WORD` / `-word` segments — required
        // for composite names like `AWS_SECRET_ACCESS_KEY` (matches on
        // `SECRET_ACCESS_KEY`) and `DB_PASSWORD_PRIMARY`.
        //
        // Captured boundary char ($1) is preserved in the replacement so we
        // don't accidentally rewrite surrounding source.
        // Issue #68: value class is escape-aware: `\\.` matches any
        // backslash-escape sequence (`\"`, `\\`, etc.); `[^\n"]` matches
        // any other non-quote/non-newline char. Greedy `+` still stops at
        // the first UNESCAPED closing quote, so we don't over-match across
        // adjacent quoted values on the same line. The `{6,}` floor is
        // dropped — the secret-keyword anchor is sufficient (cf. #61).
        // Issue #72: bare `auth` keyword was dropped — it produced a wide
        // FP class (`auth_log_path`, `auth_db_url`, `auth_endpoint`,
        // `auth_provider`, ...). True credential-shaped keys like
        // `auth_token` / `auth_password` / `auth_secret` / `auth_key`
        // STILL redact, because the boundary char `_` satisfies
        // `[^A-Za-z0-9]` and the regex then matches forward on the
        // credential-shaped keyword (`token`, `password`, `secret`, `api_key`).
        (Regex::new(r#"(?i)(^|[^A-Za-z0-9])((?:api[_-]?key|password|secret|token|passwd)(?:[_-][A-Za-z0-9]+)*\s*[=:]\s*)"((?:\\.|[^\n"])+)""#).unwrap(),
         "$1$2\"[REDACTED]\""),
        (Regex::new(r#"(?i)(^|[^A-Za-z0-9])((?:api[_-]?key|password|secret|token|passwd)(?:[_-][A-Za-z0-9]+)*\s*[=:]\s*)'((?:\\.|[^\n'])+)'"#).unwrap(),
         "$1$2'[REDACTED]'"),
        // GitHub fine-grained PATs (#578). The legacy `ghp_`/`gho_`/... family
        // above misses these, and `github_pat_` is the format GitHub now
        // steers users toward, so the covered prefixes were the historical
        // ones. The prefix is distinctive enough to need no keyword anchor;
        // `\b` keeps it from matching inside a longer word, the same guard
        // `sk-` needed after #530.
        (Regex::new(r"\bgithub_pat_[A-Za-z0-9_]{20,}").unwrap(), "[REDACTED]"),
        // Unquoted secret assignments (#578): `PASSWORD=hunter2`.
        //
        // The quoted forms above require quotes, so `.env` files, `docker run
        // -e`, CI variable blocks and shell exports all passed through intact.
        //
        // Every constraint here was measured over 685 files of real Rust,
        // Python, TypeScript, YAML and shell, because this file has a scar
        // from widening a pattern on intuition (see `sk-` below, which ate
        // `flask-debug-true`). Reusing the case-insensitive keyword anchor of
        // the quoted forms matched **508** sites -- `token: String,`,
        // `api_key: Option<String>,`, `token = token_flag` -- and would have
        // corrupted ordinary source far worse than `sk-` ever did.
        //
        // Four restrictions take that to 5 matches with no false positives:
        //
        // 1. SCREAMING_CASE key, `=` only. Env assignments are conventionally
        //    uppercase; code identifiers are not. This is what kills the 508.
        //    Cost: YAML's `password: hunter2` is NOT covered, because `:` is
        //    what `token: String,` uses and no restriction separated them.
        // 2. Six-char floor. Kills `pf`, `yd`, `int`, and numeric config like
        //    `TOKEN_EXPIRE_MINUTES=30`. (#61 dropped this floor for the quoted
        //    forms because the quotes anchor them; unquoted has no such anchor.)
        // 3. No `.` in the value, which kills `os.getenv`, `process.env.X`,
        //    `os.environ.get`. Cost: a dotted secret (a JWT) is missed here;
        //    the quoted patterns still catch it.
        // 4. The value must run to whitespace or end of input, so a prefix of
        //    a longer expression cannot match -- without this, `API_KEY =
        //    process.env.API_KEY;` redacted `process`.
        //
        // Two constraints were tried and dropped as redundant: a keyword
        // exclusion (only `undefined` is long enough to survive the floor) and
        // an all-digits exclusion (zero digits-only values occurred). Rust's
        // regex crate has no lookaround, so the trailing delimiter is captured
        // and replaced rather than asserted.
        (Regex::new(
            r#"(^|[^A-Za-z0-9])((?:API[_-]?KEY|PASSWORD|SECRET|TOKEN|PASSWD)(?:[_-][A-Z0-9]+)*\s*=\s*)([^\s"'`()\[\];{}$.]{6,})(\s|$)"#,
        )
        .unwrap(),
        "${1}${2}[REDACTED]${4}"),
        // OpenAI-style keys
        // `\b` left-anchor matters (#530): without it, any word CONTAINING
        // "sk-" matched. `flask-debug-true` became `fla[REDACTED]` and
        // `flask-sqlalchemy` became `fla[REDACTED]`, so Python source
        // mentioning Flask was corrupted before the reviewer ever saw it.
        // A boundary exists before `sk-` in `"sk-proj-..."` (quote is a
        // non-word char) but not inside `flask-` (`a` and `s` are both word
        // chars), which is exactly the distinction wanted.
        (Regex::new(r"\bsk-[a-zA-Z0-9\-]{6,}").unwrap(), "[REDACTED]"),
        // URLs with passwords: protocol://user:password@host.
        // Floor at 1 char: short passwords are rare in practice, but the
        // surrounding `://USER:` ... `@` context anchors the match well
        // enough that we don't need a length floor as a precision filter.
        (Regex::new(r"(://[^:/@]+:)([^@\s]+)(@)").unwrap(), "${1}[REDACTED]${3}"),
    ]
});

/// The one way to put untrusted model output or reviewed source into a log.
///
/// #574. Redaction is a chokepoint on the *outbound* path -- `post_json`
/// redacts every request body so no LLM call can leak a secret (#530). Logs are
/// a different sink and nothing covered them. The judge logged a 200-char
/// prefix of the raw response on two parse-failure paths, and #546 established
/// that a model can be talked into echoing text straight out of the file it was
/// shown, so "the response" and "the reviewed source" are not separable
/// categories.
///
/// Order matters and is the reason this is a function rather than a convention.
/// Redaction runs **before** truncation: truncating first can cut a secret in
/// half so the pattern no longer matches, and the surviving half is still a
/// secret. Cutting a `[REDACTED]` marker in half, by contrast, costs nothing.
///
/// Control characters go too. A log line is usually read in a terminal, and
/// ANSI escapes from an attacker-influenced response can rewrite what the
/// reader sees -- the same argument `output::strip_control_chars` makes for
/// findings rendered to a TTY.
pub fn for_log(text: &str, max_chars: usize) -> String {
    let redacted = redact_secrets(text);
    let cleaned: String = redacted
        .chars()
        .map(|c| {
            if c == '\n' || c == '\t' {
                ' '
            } else if c.is_control() {
                '\u{FFFD}'
            } else {
                c
            }
        })
        .collect();
    if cleaned.chars().count() <= max_chars {
        return cleaned;
    }
    let kept: String = cleaned.chars().take(max_chars).collect();
    format!("{kept}...[truncated]")
}

pub fn redact_secrets(text: &str) -> String {
    let mut result = text.to_string();
    for (pattern, replacement) in PATTERNS.iter() {
        result = pattern.replace_all(&result, *replacement).to_string();
    }
    result
}

/// [`redact_secrets`] that keeps every line: a secret spanning N lines
/// becomes its marker on the first and `[REDACTED]` on each of the rest.
/// For text that is numbered or cut by line afterwards (#787: a diff view
/// numbers the file's lines by position and may crop it, and a crop
/// through an unredacted key leaves a half no pattern matches), so the
/// redaction must run on the whole text first without moving any line.
pub fn redact_keeping_lines(text: &str) -> String {
    let mut result = text.to_string();
    for (pattern, replacement) in PATTERNS.iter() {
        result = pattern
            .replace_all(&result, |caps: &regex::Captures<'_>| {
                let mut out = String::new();
                caps.expand(replacement, &mut out);
                // Only the newlines the replacement dropped are put back: a
                // capture (`${4}`, a `\s*` before a quoted value) may already
                // carry some (Codex on #787). Captures are disjoint parts of
                // the match, so the replacement never has more.
                let matched = &caps[0];
                let lost = matched
                    .matches('\n')
                    .count()
                    .saturating_sub(out.matches('\n').count());
                let pieces: Vec<&str> = matched.split('\n').collect();
                for piece in &pieces[pieces.len() - lost..] {
                    out.push('\n');
                    if !piece.is_empty() {
                        out.push_str("[REDACTED]");
                    }
                }
                out
            })
            .into_owned();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_aws_key() {
        let input = r#"AWS_ACCESS_KEY_ID = "AKIAIOSFODNN7EXAMPLE""#;
        let output = redact_secrets(input);
        assert!(!output.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(output.contains("[REDACTED]"));
    }

    #[test]
    fn does_not_redact_words_merely_containing_sk_dash() {
        // #530: the `sk-` pattern had no left anchor, so any word CONTAINING
        // it matched. Real corpus damage, not hypothetical -- this repo's own
        // sources had `flask-debug-true` rewritten to `fla[REDACTED]` and
        // `flask-sqlalchemy` to `fla[REDACTED]`, corrupting Python source
        // before the reviewer saw it. Routing the skills path through
        // redaction (#530) would have spread that to every --axes review.
        for input in [
            "rules/python/tests/flask-debug-true.py",
            "https://pypistats.org/api/packages/flask-sqlalchemy/recent",
        ] {
            assert_eq!(
                redact_secrets(input),
                input,
                "must not redact inside a larger word: {input}"
            );
        }
    }

    /// #652: numbered input can put a `12| ` prefix between `Bearer` and a
    /// token on the following line; the prefix must not shield the token.
    #[test]
    fn bearer_token_on_the_next_numbered_line_is_still_redacted() {
        let out = redact_secrets("11| Authorization: Bearer\n12| eyJhbGciOiJIUzI1NiJ9.abc.def");
        assert!(!out.contains("eyJhbGci"), "{out}");
        assert!(out.contains("Bearer [REDACTED]"), "{out}");
    }

    #[test]
    fn still_redacts_a_genuine_sk_key_at_a_boundary() {
        // The other half: anchoring must not stop real keys being caught.
        for input in [
            "API_KEY = \"sk-proj-abc123def456\"",
            "Bearer sk-live-0123456789abcdef",
            "sk-CANARY1234567890abcdefghijklmnop",
        ] {
            let out = redact_secrets(input);
            assert!(
                out.contains("[REDACTED]"),
                "genuine key must still be redacted: {input} -> {out}"
            );
        }
    }

    #[test]
    fn redact_generic_api_key_env() {
        let input = r#"API_KEY = "sk-proj-abc123def456""#;
        let output = redact_secrets(input);
        assert!(!output.contains("sk-proj-abc123def456"));
    }

    #[test]
    fn redact_preserves_getenv_calls() {
        let input = "api_key = os.getenv('API_KEY')";
        let output = redact_secrets(input);
        assert_eq!(input, output, "getenv calls should NOT be redacted");
    }

    #[test]
    fn redact_preserves_bare_variable_assignment() {
        let input = "api_key=openai_api_key";
        let output = redact_secrets(input);
        assert_eq!(
            input, output,
            "Bare variable references should NOT be redacted"
        );
    }

    #[test]
    fn redact_preserves_variable_references() {
        let input = "api_key = os.getenv('OPENAI_API_KEY')\nopenai_api_key = config.api_key";
        let output = redact_secrets(input);
        assert_eq!(
            input, output,
            "Variable references and function calls should NOT be redacted"
        );
    }

    #[test]
    fn redact_bearer_token() {
        let input =
            r#"Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abc123"#; // nosemgrep: detected-jwt-token
        let output = redact_secrets(input);
        assert!(!output.contains("eyJhbGciOiJIUzI1NiJ9"));
    }

    #[test]
    fn redact_password_in_url() {
        let input = "postgres://user:s3cretP4ss@localhost:5432/db";
        let output = redact_secrets(input);
        assert!(!output.contains("s3cretP4ss"));
    }

    #[test]
    fn redact_short_password_in_url() {
        // Issue #61: previously the URL-password regex required {3,}
        // characters, letting 1- and 2-char passwords leak through. Real
        // short passwords are rare but the floor was arbitrary.
        let cases = [
            ("postgres://user:a@host", "a"),
            ("postgres://user:ab@host", "ab"),
        ];
        for (input, password) in cases {
            let output = redact_secrets(input);
            assert!(
                !output.contains(&format!(":{password}@")),
                "short password {password:?} leaked through; output: {output}"
            );
        }
    }

    #[test]
    fn redact_preserves_normal_code() {
        let input = "fn main() {\n    let x = 42;\n    println!(\"{}\", x);\n}";
        let output = redact_secrets(input);
        assert_eq!(input, output);
    }

    #[test]
    fn redact_does_not_match_inside_larger_identifier() {
        // Regression: previously the unanchored alternation matched the `auth`
        // substring in `oauth` and the `token` substring in `mytoken`, redacting
        // benign value strings that happened to be assigned to non-secret vars.
        let input = "let oauth = \"client_id_abc123\";\nlet mytoken = \"opaque_value\";";
        let output = redact_secrets(input);
        assert_eq!(
            input, output,
            "non-secret identifiers ending in auth/token must not be redacted; got: {output}"
        );
    }

    #[test]
    fn redact_multiple_secrets_in_one_text() {
        let input = "KEY=\"sk-test-123\"\nPASSWORD=\"hunter2-pass\"\nfn safe() {}";
        let output = redact_secrets(input);
        assert!(!output.contains("sk-test-123"));
        assert!(!output.contains("hunter2-pass"));
        assert!(output.contains("fn safe() {}"));
    }

    /// 64-char base64 lines, as in a real PEM body.
    fn key_body(lines: usize) -> Vec<String> {
        (0..lines)
            .map(|i| format!("KEYBODY{i:03}{}", "Ab9+/".repeat(11)))
            .collect()
    }

    /// #787: a crop (line cap, focused view, hunk boundary) can leave the
    /// BEGIN half of a key with no END. The block pattern needs both, so
    /// the half used to pass; it now redacts to the end of the text.
    #[test]
    fn an_unterminated_private_key_is_redacted_to_the_end() {
        for prefix in ["", "  12| ", "+"] {
            let numbered: String = key_body(4)
                .iter()
                .map(|l| format!("{prefix}{l}\n"))
                .collect();
            let input =
                format!("fn before() {{}}\n{prefix}-----BEGIN RSA PRIVATE KEY-----\n{numbered}");
            let out = redact_secrets(&input);
            // Messages name the case, never the text (fixture key material).
            assert!(!out.contains("KEYBODY"), "{prefix:?}: key body survived");
            assert!(out.starts_with("fn before() {}\n"), "{prefix:?}: head lost");
            assert!(
                out.contains("[REDACTED PRIVATE KEY]"),
                "{prefix:?}: no marker"
            );
        }
    }

    /// #787: the other half: an END with no BEGIN above it takes the
    /// contiguous base64 lines above it, and nothing before them.
    #[test]
    fn an_orphan_private_key_end_takes_the_base64_lines_above_it() {
        for prefix in ["", "  12| ", " "] {
            let numbered: String = key_body(4)
                .iter()
                .map(|l| format!("{prefix}{l}\n"))
                .collect();
            let input = format!(
                "fn before() {{}}\n{numbered}{prefix}-----END RSA PRIVATE KEY-----\nfn after() {{}}\n"
            );
            let out = redact_secrets(&input);
            assert!(!out.contains("KEYBODY"), "{prefix:?}: key body survived");
            assert!(out.starts_with("fn before() {}\n"), "{prefix:?}: head lost");
            assert!(out.ends_with("fn after() {}\n"), "{prefix:?}: tail lost");
        }
    }

    /// A real PEM body ends on a short line (`...Q==`). A crop that keeps
    /// only the last lines leaves that short line, and maybe nothing else,
    /// above the END; the full-length-line rule let it through (quorum on
    /// #787).
    #[test]
    fn an_orphan_end_takes_a_short_last_line() {
        for prefix in ["", "  12| ", "+"] {
            let full = key_body(2)
                .iter()
                .map(|l| format!("{prefix}{l}\n"))
                .collect::<String>();
            for above in [full.as_str(), ""] {
                let input = format!(
                    "fn before() {{}}\n{above}{prefix}KEYBODYtailQ==\n{prefix}-----END RSA PRIVATE KEY-----\nfn after() {{}}\n"
                );
                let out = redact_secrets(&input);
                let case = format!("{prefix:?}, full lines above: {}", !above.is_empty());
                assert!(!out.contains("KEYBODY"), "{case}: key body survived");
                assert!(out.starts_with("fn before() {}\n"), "{case}: head lost");
                assert!(out.ends_with("fn after() {}\n"), "{case}: tail lost");
            }
        }
    }

    /// A PEM parser names the markers in string literals. Neither rule may
    /// fire without key material next to the marker.
    #[test]
    fn marker_literals_without_key_material_are_left_alone() {
        // Each marker alone: with both, the block rule has always taken the
        // text between them.
        let begin = "if line.starts_with(\"-----BEGIN RSA PRIVATE KEY-----\") {\n    parse_remaining_lines_of_the_key();\n}\nfn after() {}\n";
        assert_eq!(redact_secrets(begin), begin);
        let end = "fn before() {}\nlet end = \"-----END RSA PRIVATE KEY-----\";\nfn after() {}\n";
        assert_eq!(redact_secrets(end), end);
    }

    /// Codex on #787: a replacement that carries a newline through a
    /// capture (`${4}` of the unquoted assignment, the `\s*` before a
    /// quoted value) was padded with a second one.
    #[test]
    fn redact_keeping_lines_does_not_add_a_line_a_capture_kept() {
        for (i, src) in [
            "PASSWORD=hunter2xyz\nfn after() {}\n",
            "let password =\n    \"hunter2-pass\";\nfn after() {}\n",
        ]
        .into_iter()
        .enumerate()
        {
            let out = redact_keeping_lines(src);
            assert_ne!(out, src, "case #{i}: nothing was redacted");
            assert_eq!(
                out.lines().count(),
                src.lines().count(),
                "case #{i}: line count changed"
            );
            assert!(out.ends_with("fn after() {}\n"), "case #{i}: tail lost");
        }
    }

    /// Every pattern, every placement: the line count and the trailing
    /// newline survive `redact_keeping_lines` exactly.
    #[test]
    fn redact_keeping_lines_keeps_lines_for_every_pattern() {
        let key = key_body(3).join("\n");
        let secrets = [
            format!("-----BEGIN RSA PRIVATE KEY-----\n{key}\n-----END RSA PRIVATE KEY-----"),
            format!("-----BEGIN RSA PRIVATE KEY-----\n{key}"),
            format!("{key}\n-----END RSA PRIVATE KEY-----"),
            "AKIAIOSFODNN7EXAMPLE".to_string(),
            format!("ghp_{}", "a".repeat(36)),
            "xoxb-123-456-abcdef".to_string(),
            format!("sk_live_{}", "a".repeat(24)),
            format!("AC{}", "a".repeat(32)),
            "Bearer abc.def-ghi".to_string(),
            "Bearer\n  42| abcdefghi".to_string(),
            "api_key = \"abc\\\"def\"".to_string(),
            "token:\n 'abcdef'".to_string(),
            format!("github_pat_{}", "a".repeat(22)),
            "PASSWORD=hunter2xyz".to_string(),
            "PASSWORD =\n hunter2xyz".to_string(),
            "sk-abcdefgh".to_string(),
            "postgres://user:pa55@host/db".to_string(),
        ];
        // Messages name the case by index, never its text: the fixtures are
        // credential-shaped, and a failing assert would print them.
        for (si, secret) in secrets.iter().enumerate() {
            for (pi, (before, after)) in [
                ("", ""),
                ("", "\n"),
                ("a\n", "\nb\n"),
                ("a\n", "\nb"),
                ("x ", " y\n"),
                ("\n\n", "\n\n"),
            ]
            .into_iter()
            .enumerate()
            {
                let src = format!("{before}{secret}{after}");
                let out = redact_keeping_lines(&src);
                assert_eq!(
                    out.lines().count(),
                    src.lines().count(),
                    "line count changed: secret #{si}, placement #{pi}"
                );
                assert_eq!(
                    out.ends_with('\n'),
                    src.ends_with('\n'),
                    "trailing newline changed: secret #{si}, placement #{pi}"
                );
            }
        }
    }

    /// The views number lines by position in the file, so the source is
    /// redacted before any crop with every line kept (#787).
    #[test]
    fn redact_keeping_lines_keeps_the_line_count() {
        let body = key_body(5).join("\n");
        let src = format!(
            "fn a() {{}}\nconst K: &str = \"-----BEGIN RSA PRIVATE KEY-----\n{body}\n-----END RSA PRIVATE KEY-----\";\nfn b() {{}}\n"
        );
        let out = redact_keeping_lines(&src);
        assert!(!out.contains("KEYBODY"), "{out}");
        assert_eq!(out.lines().count(), src.lines().count(), "{out}");
        assert_eq!(out.lines().last(), Some("fn b() {}"));
        assert_eq!(out.lines().next(), Some("fn a() {}"));
        let plain = "fn main() {}\n";
        assert_eq!(redact_keeping_lines(plain), plain);
    }

    #[test]
    fn redact_private_key_block() {
        let input =
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\n-----END RSA PRIVATE KEY-----";
        let output = redact_secrets(input);
        assert!(!output.contains("MIIEpAIBAAKCAQEA"));
        assert!(output.contains("[REDACTED"));
    }

    #[test]
    fn redact_aws_secret_access_key_composite_name() {
        // The current alternation requires the secret keyword to sit
        // immediately before `=` or `:`. AWS_SECRET_ACCESS_KEY suffixes
        // `secret` with `_ACCESS_KEY`, so without composite-name handling
        // the value goes through to the LLM verbatim.
        let input = r#"AWS_SECRET_ACCESS_KEY = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY""#;
        let output = redact_secrets(input);
        assert!(
            !output.contains("wJalrXUtnFEMI"),
            "AWS_SECRET_ACCESS_KEY value must be redacted; got: {output}"
        );
    }

    #[test]
    fn redact_db_password_composite_name() {
        let input = r#"DB_PASSWORD_PRIMARY = "hunter2-prod""#;
        let output = redact_secrets(input);
        assert!(
            !output.contains("hunter2-prod"),
            "composite *_PASSWORD_* name must be redacted; got: {output}"
        );
    }

    #[test]
    fn redact_github_token() {
        let input = r#"GITHUB_TOKEN = "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefgh""#;
        let output = redact_secrets(input);
        assert!(!output.contains("ghp_ABCDEF"));
    }

    #[test]
    fn redact_aws_temporary_credentials() {
        let input = "AWS_KEY=ASIAXXX1234567890123"; // nosemgrep: detected-aws-access-key-id-value
        let output = redact_secrets(input);
        assert!(!output.contains("ASIAXXX123456789"));
    }

    #[test]
    fn redact_slack_token() {
        let input = "SLACK_TOKEN=xoxb-123456-789012-abcdef123456";
        let output = redact_secrets(input);
        assert!(!output.contains("xoxb-"));
    }

    #[test]
    fn redact_stripe_key() {
        let input = "STRIPE_KEY=sk_live_abc123def456ghi789jkl012"; // nosemgrep: detected-stripe-api-key
        let output = redact_secrets(input);
        assert!(!output.contains("sk_live_"));
    }

    #[test]
    fn redact_quoted_secret_with_escaped_quote_in_value() {
        // Issue #68: PASSWORD="pa\"ssword" — the value class [^\n"]{6,}
        // stops at the first " and the {6,} floor fails on the 3-char
        // prefix `pa\`, so the secret leaks through.
        let cases = [r#"PASSWORD = "pa\"ssword""#, r#"API_KEY = "abc\"def""#];
        for input in cases {
            let output = redact_secrets(input);
            assert!(
                output.contains("[REDACTED]"),
                "expected redaction for {input:?}; got: {output}"
            );
            // Tighten: assert inner secret bytes are gone.
            assert!(
                !output.contains("ssword") && !output.contains("def"),
                "secret bytes leaked through; got: {output}"
            );
        }
    }

    #[test]
    fn redact_quoted_secret_with_escaped_single_quote_in_value() {
        let input = r#"TOKEN = 'it\'s-secret'"#;
        let output = redact_secrets(input);
        assert!(output.contains("[REDACTED]"));
        assert!(!output.contains("s-secret"));
    }

    #[test]
    fn redact_does_not_consume_trailing_quote_after_escaped_quoted_value() {
        // Greedy escape-aware class must still stop at the FIRST unescaped
        // closing quote — not consume everything between first and last "
        // on the line.
        let input = r#"PASSWORD = "pa\"ssword" PUBLIC = "visible""#;
        let output = redact_secrets(input);
        assert!(
            output.contains("[REDACTED]"),
            "expected redaction; got: {output}"
        );
        // The non-secret keyword `PUBLIC` is not in the secret-keyword
        // anchor list, so its value should remain literally visible.
        assert!(
            output.contains("visible"),
            "regex over-matched and ate trailing keyword's value; got: {output}"
        );
    }

    #[test]
    fn redact_does_not_match_empty_quoted_value() {
        // Without the {6,} floor, the value class (?:\\.|[^\n"])+ requires
        // at least one char — empty quoted value should not redact.
        // (`+` is one-or-more; this pins that we didn't accidentally use `*`.)
        let input = r#"PASSWORD = """#;
        let output = redact_secrets(input);
        assert!(
            !output.contains("[REDACTED]"),
            "empty quoted value should not match; got: {output}"
        );
    }

    // ----- Issue #72: drop bare `auth` keyword -----

    #[test]
    fn redact_does_not_match_auth_log_path() {
        let input = r#"auth_log_path = "/var/log/auth.log""#;
        assert_eq!(
            input,
            redact_secrets(input).as_str(),
            "auth_log_path is a path, not a credential"
        );
    }

    #[test]
    fn redact_does_not_match_auth_db_url() {
        let input = r#"auth_db_url = "postgres://app@db.local:5432/auth""#;
        assert_eq!(
            input,
            redact_secrets(input).as_str(),
            "auth_db_url with no embedded password should not be redacted"
        );
    }

    #[test]
    fn redact_does_not_match_auth_endpoint() {
        let input = r#"auth_endpoint = "https://login.example.com/oauth/token""#;
        assert_eq!(input, redact_secrets(input).as_str());
    }

    #[test]
    fn redact_does_not_match_auth_provider() {
        let input = r#"auth_provider = "okta""#;
        assert_eq!(input, redact_secrets(input).as_str());
    }

    #[test]
    fn redact_does_not_match_authority_or_authorize() {
        // Regression guard: confirm `authority`/`authorize_url` pass through
        // unchanged. Note the current regex also doesn't match these (the
        // char after `auth` is `o`, which is neither `_`/`-` nor `\s`/`=`/`:`),
        // so this is a guard, not a RED test.
        for input in [
            r#"authority = "main""#,
            r#"authorize_url = "/oauth/authorize""#,
        ] {
            assert_eq!(
                input,
                redact_secrets(input).as_str(),
                "authority/authorize_* are not credentials; got: {}",
                redact_secrets(input)
            );
        }
    }

    #[test]
    fn redact_does_not_match_bare_auth_assignment() {
        // Locked behavior change for #72: `auth = "okta"` is no longer
        // redacted (was: bare `auth` keyword caught it). The argument is that
        // bare `auth = "..."` is rare in real configs and the value is more
        // likely a provider name than a secret. If you intend to revert this,
        // you'll need to delete this test first — that's the signal we want.
        let input = r#"auth = "okta""#;
        assert_eq!(input, redact_secrets(input).as_str());
    }

    #[test]
    fn redact_still_matches_auth_token_via_token_keyword() {
        // `auth_token` still redacts: boundary `_` satisfies `[^A-Za-z0-9]`,
        // then the `token` keyword matches forward. See plan #72 for full reasoning.
        let input = r#"auth_token = "abc123secret""#;
        let output = redact_secrets(input);
        assert!(
            output.contains("[REDACTED]"),
            "auth_token IS a credential and must still be redacted via the `token` keyword. got: {output}"
        );
        assert!(
            !output.contains("abc123secret"),
            "secret value leaked. got: {output}"
        );
    }

    #[test]
    fn redact_still_matches_auth_credential_keyword_case_insensitive() {
        // Pin the (?i) flag still works for auth_<credential> after dropping
        // bare `auth`. Each case must redact via its credential-shaped suffix.
        for input in [
            r#"Auth_Token = "tok1""#,   // via `token`
            r#"AUTH_PASSWORD = "pw1""#, // via `password`
            r#"auth-secret = "shh""#,   // via `secret` (hyphen variant)
            r#"AUTH_API_KEY = "ak""#,   // via `api_key` suffix chain
        ] {
            let output = redact_secrets(input);
            assert!(
                output.contains("[REDACTED]"),
                "case-insensitive auth_<credential> must still redact: input={input:?}, got={output}"
            );
        }
    }

    #[test]
    fn redact_still_matches_bare_token_password_secret_key() {
        // Regression guard: the four other keywords must still match bare
        // assignments after the regex change. Loop is fine here — failure
        // message names the keyword.
        for (input, kw) in [
            (r#"PASSWORD = "hunter2""#, "password"),
            (r#"SECRET = "shh""#, "secret"),
            (r#"TOKEN = "tok123""#, "token"),
            (r#"API_KEY = "ak_456""#, "api_key"),
            (r#"PASSWD = "pw1""#, "passwd"),
        ] {
            let output = redact_secrets(input);
            assert!(
                output.contains("[REDACTED]"),
                "{kw} keyword regressed: input={input:?}, got={output}"
            );
        }
    }

    // ── #574: for_log ──────────────────────────────────────────────────────

    #[test]
    fn for_log_redacts_before_it_truncates() {
        // The secret sits past the cut. Truncating first would drop it, which
        // looks safe -- but then a shorter secret straddling the boundary
        // would survive as a half. Redaction has to run on the whole string.
        let key = "ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let text = format!("{}{key}", "x".repeat(400));
        let out = for_log(&text, 200);
        assert!(!out.contains(key), "secret survived: {out}");
    }

    #[test]
    fn for_log_redacts_a_secret_that_straddles_the_cut() {
        // The case truncate-then-redact gets wrong: half the token is inside
        // the window, so a naive implementation emits a real prefix of a real
        // credential.
        let key = "ghp_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let text = format!("{}{key} trailing", "y".repeat(180));
        let out = for_log(&text, 200);
        assert!(!out.contains("ghp_bbbb"), "secret prefix survived: {out}");
    }

    #[test]
    fn for_log_truncates_and_says_so() {
        let out = for_log(&"z".repeat(500), 100);
        assert!(out.ends_with("...[truncated]"), "{out}");
        assert!(out.chars().count() < 150);
        // Short input passes through untouched, so the marker means something.
        assert_eq!(for_log("short", 100), "short");
    }

    #[test]
    fn for_log_neutralises_control_characters() {
        let out = for_log("before\u{1b}[2J\u{7}after\nnext", 200);
        assert!(!out.contains('\u{1b}'), "ANSI escape survived: {out:?}");
        assert!(!out.contains('\u{7}'), "BEL survived: {out:?}");
        assert!(
            !out.contains('\n'),
            "newline can forge a second log line: {out:?}"
        );
        assert!(out.contains("before") && out.contains("after"));
    }

    #[test]
    fn for_log_counts_chars_not_bytes() {
        // A byte-based cut would panic or split a code point here.
        let out = for_log(&"\u{65e5}".repeat(300), 100);
        assert!(out.starts_with('\u{65e5}'));
        assert!(out.ends_with("...[truncated]"));
    }

    // ── #578: unquoted assignments and fine-grained GitHub PATs ───────────

    #[test]
    fn github_fine_grained_pat_is_redacted() {
        let out =
            redact_secrets("github_pat_11ABCDEFG0aBcDeFgHiJkL_mNoPqRsTuVwXyZ0123456789AbCdEf");
        assert_eq!(out, "[REDACTED]", "got {out}");
    }

    #[test]
    fn github_pat_prefix_inside_a_longer_word_is_left_alone() {
        // The guard `sk-` needed after #530: a word boundary, so a identifier
        // that merely contains the prefix is not eaten.
        let input = "mygithub_pat_of_behaviour_documented_here";
        assert_eq!(redact_secrets(input), input);
    }

    #[test]
    fn unquoted_env_assignments_are_redacted() {
        for input in [
            "PASSWORD=hunter2",
            "export PASSWORD=hunter2",
            "API_KEY=sk-proj-abc123def456",
            "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMIK7MDENGbPxRfiCY",
            "GITHUB_TOKEN=xyzzyabcdefghij",
        ] {
            let out = redact_secrets(input);
            assert!(
                out.contains("[REDACTED]"),
                "{input:?} was not redacted: {out}"
            );
            assert!(
                !out.contains("hunter2") && !out.contains("abc123def456"),
                "the value survived: {out}"
            );
        }
    }

    /// The half that matters more, and the half this file has been burned by.
    ///
    /// Reusing the quoted forms' case-insensitive keyword anchor for the
    /// unquoted case matched 508 sites across 685 real files -- `token:
    /// String,` and friends -- which would have corrupted ordinary source far
    /// worse than `sk-` ever did to `flask-debug-true`. Each case below is one
    /// of the classes that measurement turned up.
    #[test]
    fn ordinary_source_is_not_eaten_by_the_unquoted_pattern() {
        for input in [
            "    token: String,",
            "    api_key: Option<String>,",
            "    let token = token_flag",
            "    let secret = compute();",
            "PASSWORD = None",
            "API_KEY = process.env.API_KEY;",
            "SECRET_KEY = os.getenv",
            "ACCESS_TOKEN_EXPIRE_MINUTES=30",
            "PASSWORD=abc",
            "from flask import Flask  # flask-debug-true",
        ] {
            assert_eq!(
                redact_secrets(input),
                input,
                "{input:?} must pass through untouched"
            );
        }
    }

    /// Known and deliberate gaps, recorded so they are decisions rather than
    /// surprises. Both fall out of the restrictions that made the pattern
    /// safe; see the comment on the regex.
    #[test]
    fn documented_gaps_in_the_unquoted_pattern() {
        // `:` is what `token: String,` uses, so YAML scalars are out of scope.
        let yaml = "password: hunter2value";
        assert_eq!(redact_secrets(yaml), yaml);
        // A dotted value is excluded to spare `os.getenv`; the quoted patterns
        // still cover the quoted form of the same secret.
        let dotted = "TOKEN=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0";
        assert_eq!(redact_secrets(dotted), dotted);
    }
}

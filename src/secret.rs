//! Deterministic secret detectors.
//!
//! Hive Memory is durable by design, so write-time detection must be local,
//! cheap, and conservative. Findings expose detector IDs only; matched secret
//! values must never be returned to CLI errors, hook JSON, or doctor output.

use serde::Serialize;
use std::collections::BTreeSet;

/// Stable detector ID for likely credentials in assignments.
pub(crate) const ASSIGNMENT_DETECTOR: &str = "secret-assignment";

/// One likely-secret detector hit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SecretFinding {
    /// Stable detector id suitable for CLI output and tests.
    pub detector_id: String,
}

/// Detect likely secrets in text without returning the matched values.
///
/// V1 intentionally favors obvious credentials over broad entropy matching to
/// avoid blocking normal technical notes. More detectors can be added behind
/// this API without changing the write-path privacy contract.
pub fn detect(text: &str) -> Vec<SecretFinding> {
    detect_with(text, Assignments::All)
}

/// [`detect`] for short labels, where "Password: rotation policy" is a title
/// and no assignment.
pub fn detect_in_label(text: &str) -> Vec<SecretFinding> {
    detect_with(text, Assignments::None)
}

/// [`detect`] for a prompt. A hit only costs that prompt its recall, silently,
/// and prompts carry pasted logs: names that are everyday words do not count.
pub fn detect_in_prompt(text: &str) -> Vec<SecretFinding> {
    detect_with(text, Assignments::ClearNames)
}

/// Which assignments count as credentials.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Assignments {
    None,
    ClearNames,
    All,
}

fn detect_with(text: &str, assignments: Assignments) -> Vec<SecretFinding> {
    let mut detectors = BTreeSet::new();

    if looks_like_private_key(text) {
        detectors.insert("private-key");
    }
    if contains_aws_access_key_id(text) {
        detectors.insert("aws-access-key-id");
    }
    if contains_github_token(text) {
        detectors.insert("github-token");
    }
    if contains_service_token(text) {
        detectors.insert("service-token");
    }
    if contains_webhook(text) {
        detectors.insert("webhook-url");
    }
    if contains_url_password(text) {
        detectors.insert("url-password");
    }
    if assignments != Assignments::None
        && contains_assignment_secret(text, assignments == Assignments::All)
    {
        detectors.insert(ASSIGNMENT_DETECTOR);
    }

    detectors
        .into_iter()
        .map(|detector_id| SecretFinding {
            detector_id: detector_id.to_owned(),
        })
        .collect()
}

fn looks_like_private_key(text: &str) -> bool {
    text.contains("-----BEGIN ") && text.contains("PRIVATE KEY-----")
}

fn contains_aws_access_key_id(text: &str) -> bool {
    tokens(text).any(|token| {
        token.len() == 20
            && (token.starts_with("AKIA") || token.starts_with("ASIA"))
            && token
                .chars()
                .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit())
    })
}

fn contains_github_token(text: &str) -> bool {
    tokens(text).any(|token| {
        ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"]
            .iter()
            .any(|prefix| token.starts_with(prefix))
            && token.len() >= 30
    })
}

/// Fixed prefixes that services give their credentials, the shortest length of a
/// whole token, and of the longest generated-looking word in it.
///
/// A prefix alone is not enough: notes name them in prose ("`xoxb-` tokens"),
/// and packages and settings start like some of them. The word tells
/// `hf_xet-1.1.5-cp37-abi3-manylinux2014_x86_64.whl` from a token.
const SERVICE_TOKENS: &[(&str, usize, usize)] = &[
    ("github_pat_", 40, 20),
    ("glpat-", 26, 8),
    ("gldt-", 25, 8),
    ("sk-ant-", 40, 12),
    ("sk-proj-", 40, 12),
    ("sk-svcacct-", 40, 12),
    ("xoxa-", 24, 10),
    ("xoxb-", 24, 10),
    ("xoxe-", 24, 10),
    ("xoxe.", 24, 10),
    ("xoxp-", 24, 10),
    ("xoxr-", 24, 10),
    ("xoxs-", 24, 10),
    ("xapp-", 24, 10),
    ("AIza", 39, 8),
    ("hf_", 30, 26),
    ("npm_", 40, 36),
    ("pypi-", 40, 16),
    ("dckr_pat_", 30, 8),
    ("dckr_oat_", 30, 8),
    ("tskey-", 24, 10),
];

fn contains_service_token(text: &str) -> bool {
    tokens(text).any(|token| {
        is_jwt(token)
            || SERVICE_TOKENS.iter().any(|(prefix, length, word)| {
                token.len() >= *length
                    && token.strip_prefix(prefix).is_some_and(|rest| {
                        has_generated_word(rest, *word) && !is_placeholder(rest)
                    })
            })
    })
}

/// Whether `token` is a signed JSON Web Token: two JSON objects in Base64, whose
/// `{"` always reads `eyJ`, and a signature.
fn is_jwt(token: &str) -> bool {
    let parts = token.trim_end_matches('.').split('.').collect::<Vec<_>>();
    matches!(parts.as_slice(), [head, claims, signature]
        if head.starts_with("eyJ") && claims.starts_with("eyJ") && signature.len() >= 16)
}

/// Whether text has both letters and digits, as generated values practically
/// always do and hyphenated words do not.
fn looks_random(text: &str) -> bool {
    text.bytes().any(|byte| byte.is_ascii_digit())
        && text.bytes().any(|byte| byte.is_ascii_alphabetic())
}

/// Whether text has an unbroken word of at least `length` characters that looks
/// generated: with both letters and digits, or so long and of mixed case that
/// it is no name. References (`vault:kv2/lab`, `env.NPM_TOKEN_V2`) and hyphenated
/// words with a number have only short words or plain ones.
fn has_generated_word(text: &str, length: usize) -> bool {
    text.split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| word.len() >= length)
        .any(|word| {
            let mixed_case = word.bytes().any(|byte| byte.is_ascii_lowercase())
                && word.bytes().any(|byte| byte.is_ascii_uppercase());
            // Hugging Face tokens are 34 letters without a digit.
            looks_random(word) || (word.len() >= 30 && mixed_case)
        })
}

fn is_placeholder(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    PLACEHOLDERS.iter().any(|word| lower.contains(word))
        || ["xxxx", "1password"]
            .iter()
            .any(|word| lower.contains(word))
}

/// Whether text has an incoming webhook, whose URL is the credential itself.
fn contains_webhook(text: &str) -> bool {
    text.split("hooks.slack.com/services/").skip(1).any(|rest| {
        let path = rest
            .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '/'))
            .next()
            .unwrap_or_default();
        path.len() >= 30 && path.matches('/').count() >= 2 && !is_placeholder(path)
    })
}

/// Whether text has a URL that carries a password: `scheme://user:password@host`.
fn contains_url_password(text: &str) -> bool {
    text.split("://").skip(1).any(|rest| {
        let authority = rest
            .split(|ch: char| {
                ch.is_whitespace()
                    || matches!(
                        ch,
                        '/' | '?' | '#' | '"' | '\'' | '`' | ',' | ';' | '|' | '&'
                    )
            })
            .next()
            .unwrap_or_default();
        let Some((user_info, host)) = authority.rsplit_once('@') else {
            return false;
        };
        // An image reference is no login: `docker://alpine:3.20-slim@sha256:…`.
        !(host.starts_with("sha256:") || host.starts_with("sha512:"))
            && user_info
                .split_once(':')
                .is_some_and(|(_, password)| is_generated_value(password))
    })
}

/// Whether a value is a single word that looks generated, not prose, a
/// placeholder, or a reference to a variable.
fn is_generated_value(value: &str) -> bool {
    value.len() >= 8
        && looks_random(value)
        && !value.contains(char::is_whitespace)
        && !value.contains(['<', '>', '{', '}', '$', '*'])
        && !is_placeholder(value)
}

fn contains_assignment_secret(text: &str, ambiguous_names: bool) -> bool {
    text.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        if !sensitive_name(&lower) && !(ambiguous_names && names_maybe_sensitive(&lower)) {
            return false;
        }
        // A placeholder anywhere in a value suffix masks that suffix under the
        // existing policy. Cache its last position instead of rescanning the
        // whole remaining line for each assignment in a pasted config snippet.
        let last_placeholder = PLACEHOLDERS
            .iter()
            .filter_map(|word| lower.rfind(word))
            .max();
        let value_end = line
            .trim_end()
            .trim_end_matches('"')
            .trim_end_matches('\'')
            .trim_end_matches('`')
            .len();
        // Malformed brackets/quotes can make adjacent-key scans overlap. Bound
        // total work, not input length, and fail conservatively on exhaustion:
        // dropping the rest of the line could hide a later real credential.
        let mut work = line.len().saturating_mul(8);
        line.match_indices(['=', ':']).any(|(offset, _)| {
            let key = assignment_key(&line[..offset], &mut work);
            if work == 0 {
                return true;
            }
            let Some(key) = key else { return false };
            if !spend(&mut work, key.len()) {
                return true;
            }
            // Keep every target paired with its own value, including a real
            // credential after an earlier prose label or placeholder.
            let key = key.to_ascii_lowercase();
            if sensitive_name(&key) {
                return value_looks_real(line, offset + 1, value_end, last_placeholder);
            }
            ambiguous_names && maybe_sensitive_key(&key) && {
                let value = assigned_word(&line[offset + 1..]);
                if !spend(&mut work, value.len()) {
                    return true;
                }
                is_generated_value(value)
                    && has_generated_word(value, 12)
                    && !is_path_or_code(value)
            }
        })
    })
}

fn sensitive_name(lower: &str) -> bool {
    [
        "api_key",
        "api-key",
        "secret_key",
        "secret-key",
        "access_token",
        "access-token",
        "auth_token",
        "auth-token",
        "password",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Ends of names that hold a credential often, but are also everyday words of
/// notes ("cancel_token = none", "passphrase: ask the owner"). Only a value that
/// looks generated counts for them.
const MAYBE_SENSITIVE_NAMES: &[&str] = &[
    "secret_access_key",
    "client_secret",
    "client-secret",
    "apikey",
    "_token",
    "-token",
    "passwd",
    "passphrase",
    "db_pass",
    "mail_pass",
    "smtp_pass",
    "user_pass",
];

/// Whether a line has such a name as the end of a word. `max_tokens` and
/// `hf_tokenizer` are other words.
fn names_maybe_sensitive(lower: &str) -> bool {
    MAYBE_SENSITIVE_NAMES.iter().any(|name| {
        lower.match_indices(name).any(|(start, _)| {
            !lower[start + name.len()..]
                .starts_with(|ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
        })
    })
}

/// Whether an assignment target, with its quotes and brackets, ends so.
fn maybe_sensitive_key(lower: &str) -> bool {
    let key = lower.trim_end_matches(|ch: char| !ch.is_ascii_alphanumeric());
    MAYBE_SENSITIVE_NAMES.iter().any(|name| key.ends_with(name))
}

/// Whether a value says where a credential comes from instead of being one.
fn is_path_or_code(value: &str) -> bool {
    value.starts_with(['/', '~', '.']) || value.contains(['(', '[']) || value.contains("://")
}

/// First word after an assignment, without its quotes.
fn assigned_word(rest: &str) -> &str {
    rest.trim_start()
        .trim_start_matches(['"', '\'', '`'])
        .split(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | '`' | ',' | ';' | '&'))
        .next()
        .unwrap_or_default()
}

/// Charge overlapping lexical work against a per-line budget.
fn spend(work: &mut usize, bytes: usize) -> bool {
    *work = work.saturating_sub(bytes);
    *work != 0
}

/// Read the lexical assignment target immediately before a separator.
///
/// Stop at prose boundaries rather than borrowing a distant credential name.
/// Keep sigils, formatting, and indexing because legitimate assignments also
/// appear in shell arguments, PowerShell/Ruby snippets, and structured config.
/// Single/double-quoted config keys may contain punctuation; backticks instead
/// mark code identifiers, so a backticked file path remains a prose label.
fn assignment_key<'a>(prefix: &'a str, work: &mut usize) -> Option<&'a str> {
    let trimmed = prefix.trim_end();
    if !spend(work, prefix.len() - trimmed.len()) {
        return None;
    }
    let prefix = trimmed;
    let mut opening = prefix.len();
    let mut quote = None;
    let mut brackets = Vec::new();
    for (offset, ch) in prefix.char_indices().rev() {
        if !spend(work, ch.len_utf8()) {
            return None;
        }
        if let Some(delimiter) = quote {
            if delimiter == '`' && matches!(ch, '/' | '\\') {
                return None;
            }
            opening = offset;
            if ch == delimiter {
                let escapes = prefix[..offset]
                    .bytes()
                    .rev()
                    .take_while(|byte| *byte == b'\\')
                    .count();
                if !spend(work, escapes) {
                    return None;
                }
                if escapes % 2 == 0 {
                    quote = None;
                }
            }
            continue;
        }
        if matches!(ch, '\'' | '"' | '`') {
            // An opening quote around an entire shell argument is a boundary
            // for a bare target, not an unmatched quoted configuration key.
            if !spend(work, prefix.len() - opening) {
                return None;
            }
            let formatting_only = prefix[opening..]
                .chars()
                .all(|ch| matches!(ch, '*' | '_' | '~'));
            if brackets.is_empty() && opening != prefix.len() && !formatting_only {
                break;
            }
            quote = Some(ch);
            opening = offset;
            continue;
        }
        match ch {
            ']' | ')' | '}' => brackets.push(ch),
            '[' | '(' | '{' => {
                let Some(closing) = brackets.pop() else {
                    break;
                };
                if !matches!((ch, closing), ('[', ']') | ('(', ')') | ('{', '}')) {
                    return None;
                }
            }
            _ if !brackets.is_empty() => {}
            _ if target_character(ch) => {}
            _ if ch.is_whitespace() && prefix[opening..].starts_with('[') => {}
            // A compound assignment can place punctuation between the name
            // and '='. Retain the old guard's conservative treatment without
            // maintaining a language-specific list of assignment operators.
            _ if opening == prefix.len() && !matches!(ch, '/' | '\\' | ':' | '=') => continue,
            _ => break,
        }
        opening = offset;
    }
    if quote.is_some() || !brackets.is_empty() || opening == prefix.len() {
        return None;
    }
    let before = &prefix[..opening];
    // Other punctuation can delimit assignments (for example URL query
    // parameters). Only a continued bare path disqualifies the extracted name.
    if before.ends_with(['/', '\\']) {
        return None;
    }
    Some(&prefix[opening..])
}

fn target_character(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '$' | '@' | '%' | '*' | '~')
}

const PLACEHOLDERS: &[&str] = &[
    "example",
    "placeholder",
    "changeme",
    "redacted",
    "<token>",
    "<secret>",
    "your_",
    "dummy",
];

/// Apply the existing trimmed-value policy using cached suffix information.
fn value_looks_real(
    line: &str,
    offset: usize,
    value_end: usize,
    last_placeholder: Option<usize>,
) -> bool {
    let value = line[offset..]
        .trim_start()
        .trim_start_matches('"')
        .trim_start_matches('\'')
        .trim_start_matches('`');
    let value_start = line.len() - value.len();
    value_end.saturating_sub(value_start) >= 8
        && last_placeholder.is_none_or(|position| position < value_start)
}

fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.'))
        .filter(|token| !token.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(text: &str) -> Vec<String> {
        detect(text)
            .into_iter()
            .map(|finding| finding.detector_id)
            .collect()
    }

    #[test]
    fn detects_obvious_secret_assignments_without_values() {
        let findings = ids("api_key = \"localvalueforsecretdetection\"");
        assert_eq!(findings, vec!["secret-assignment"]);
    }

    #[test]
    fn ignores_placeholder_assignments() {
        assert!(ids("api_key = \"example-token\"").is_empty());
    }

    #[test]
    fn detects_private_keys_and_known_token_shapes() {
        assert_eq!(
            ids("-----BEGIN OPENSSH PRIVATE KEY-----\nbody"),
            vec!["private-key"]
        );
        assert_eq!(
            ids("token ghp_abcdefghijklmnopqrstuvwxyz1234567890"),
            vec!["github-token"]
        );
        let aws_key = ["AKIA", "ABCDEFGHIJKLMNOP"].concat();
        assert_eq!(ids(&aws_key), vec!["aws-access-key-id"]);
    }

    #[test]
    fn detects_inline_assignment_after_prose_label() {
        // The earlier prose label must not hide the credential's own key and
        // value, even when the assignment is embedded in an ordinary sentence.
        assert_eq!(
            ids("note: the password=supersecretvalue123"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn ignores_password_reference_before_unrelated_prose_colon() {
        assert!(
            ids(
                "Keep the service password in the protected credential file. Recovery procedure: \
             retrieve the escrow copy through the approved maintenance process."
            )
            .is_empty()
        );
    }

    #[test]
    fn ignores_password_reference_before_unrelated_assignment() {
        assert!(ids(
            "The service-password.env file is escrowed separately; retention_days = thirty days."
        )
        .is_empty());
    }

    #[test]
    fn ignores_password_file_path_used_as_prose_label() {
        assert!(ids("/vault/service-password.env: keep the recovery copy current.").is_empty());
    }

    #[test]
    fn ignores_code_quoted_password_file_path_used_as_prose_label() {
        assert!(ids("`/vault/service-password.env`: keep the recovery copy current.").is_empty());
    }

    #[test]
    fn detects_later_assignment_after_harmless_assignment() {
        assert_eq!(
            ids("note: username=service-user; password=syntheticcredentialvalue"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_later_assignment_after_placeholder() {
        assert_eq!(
            ids("api_key=placeholder; password=syntheticcredentialvalue"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_quoted_json_key_after_another_property() {
        assert_eq!(
            ids(r#"{"username":"service-user","password":"syntheticcredentialvalue"}"#),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_quoted_key_with_spaces() {
        assert_eq!(
            ids("'database password': syntheticcredentialvalue"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_indexed_credential_assignment() {
        assert_eq!(
            ids(r#"config["password"] = "syntheticcredentialvalue""#),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_environment_credential_with_case_and_suffix() {
        assert_eq!(
            ids("export SERVICE_PASSWORD_VALUE=syntheticcredentialvalue"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_credential_whose_value_looks_like_a_file_path() {
        assert_eq!(
            ids("api_key = /vault/service-credential.env"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_sigil_prefixed_password_assignment() {
        assert_eq!(
            ids("$password = syntheticcredentialvalue"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_sigil_prefixed_credential_property() {
        assert_eq!(
            ids("$obj.password=syntheticcredentialvalue"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_instance_variable_password_assignment() {
        assert_eq!(
            ids("@password = syntheticcredentialvalue"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_braced_password_variable() {
        assert_eq!(
            ids("${password} = syntheticcredentialvalue"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_numerically_indexed_password_assignment() {
        assert_eq!(
            ids("password[0]=syntheticcredentialvalue"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_nested_password_indexing() {
        assert_eq!(
            ids("password[0][1]=syntheticcredentialvalue"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_password_indexing_after_whitespace() {
        assert_eq!(
            ids("password [0]=syntheticcredentialvalue"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_bold_password_label() {
        assert_eq!(
            ids("**password**: syntheticcredentialvalue"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_path_punctuation_in_quoted_config_key() {
        assert_eq!(
            ids(r#"{"service/password":"syntheticcredentialvalue"}"#),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_colon_in_quoted_config_key() {
        assert_eq!(
            ids(r#"{"password:slot":"syntheticcredentialvalue"}"#),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_sigil_in_quoted_config_key() {
        assert_eq!(
            ids(r#"{"service@password":"syntheticcredentialvalue"}"#),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_punctuation_in_indexed_config_key() {
        assert_eq!(
            ids(r#"config["service/password"]="syntheticcredentialvalue""#),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_escaped_quote_in_credential_key() {
        assert_eq!(
            ids(r#"'service\'s password': syntheticcredentialvalue"#),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_assignment_inside_a_quoted_shell_argument() {
        assert_eq!(
            ids(r#"echo "password=syntheticcredentialvalue""#),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_credential_in_first_url_query_parameter() {
        assert_eq!(
            ids("https://service.invalid/?api_key=syntheticcredentialvalue"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_credential_in_later_url_query_parameter() {
        assert_eq!(
            ids("https://service.invalid/?mode=read&password=syntheticcredentialvalue"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_conditional_credential_assignment() {
        assert_eq!(
            ids("PASSWORD ?= syntheticcredentialvalue"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn detects_append_credential_assignment() {
        assert_eq!(
            ids("PASSWORD+=syntheticcredentialvalue"),
            vec!["secret-assignment"]
        );
    }

    #[test]
    fn ignores_password_reference_in_an_unrelated_url_parameter_value() {
        assert!(ids("https://service.invalid/?label=service-password&color=bluevalue").is_empty());
    }

    #[test]
    fn accepts_long_line_of_placeholder_assignments() {
        assert!(ids(&"password=placeholder;".repeat(20_000)).is_empty());
    }

    #[test]
    fn accepts_malformed_assignment_syntax_without_credential_names() {
        assert!(ids(&"]:".repeat(2_000)).is_empty());
    }

    #[test]
    fn refuses_credential_after_long_malformed_assignment_prefix() {
        let text = format!("{} password=syntheticcredentialvalue", "]:".repeat(2_000));
        assert_eq!(ids(&text), vec!["secret-assignment"]);
    }

    #[test]
    fn detects_all_github_token_prefixes() {
        for prefix in ["gho_", "ghu_", "ghs_", "ghr_"] {
            // 4-char prefix + 36 chars comfortably clears the >= 30 length floor.
            let token = format!("token {prefix}abcdefghijklmnopqrstuvwxyz1234567890");
            assert_eq!(ids(&token), vec!["github-token"], "prefix {prefix}");
        }
    }

    /// Fake credentials are joined at run time, so that no scanner reads this
    /// file as a leak.
    #[test]
    fn detects_service_tokens() {
        let body = "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8s9T0";
        for (prefix, ..) in SERVICE_TOKENS {
            for text in [
                format!("{prefix}{body}"),
                format!("use \"{prefix}{body}\", then restart."),
            ] {
                assert_eq!(ids(&text), vec!["service-token"], "{prefix}");
            }
        }
    }

    #[test]
    fn detects_service_token_without_digits() {
        let token = ["hf_", "aBcDeFgHiJkLmNoPqRsTuVwXyZaBcDeFgH"].concat();
        assert_eq!(ids(&token), vec!["service-token"]);
        assert_eq!(ids(&format!("HF_TOKEN={token}")), vec!["service-token"]);
        let name = ["hf_", "abcdefghijklmnopqrstuvwxyzabcdefgh"].concat();
        assert!(ids(&name).is_empty());
    }

    #[test]
    fn detects_signed_web_token() {
        let head = ["eyJ", "hbGciOiJIUzI1NiJ9"].concat();
        let claims = ["eyJ", "zdWIiOiIxMjM0In0"].concat();
        let token = format!("{head}.{claims}.c2lnbmF0dXJlLXZhbHVl");
        assert_eq!(
            ids(&format!("Authorization: Bearer {token}.")),
            vec!["service-token"]
        );
        assert!(ids(&format!("{head}.{claims}")).is_empty());
        assert!(ids(&format!("{head}.{claims}.short")).is_empty());
    }

    #[test]
    fn detects_webhook_url() {
        let url = [
            "https://hooks.slack.com/",
            "services/T01ABCDEF/B01ABCDEF/a1B2c3D4e5F6",
        ]
        .concat();
        assert_eq!(ids(&url), vec!["webhook-url"]);
        assert!(ids("Posts go to hooks.slack.com/services/ URLs.").is_empty());
    }

    #[test]
    fn detects_password_in_url() {
        let url = ["postgres://app:", "a1B2c3D4e5", "@db.invalid:5432/app"].concat();
        assert_eq!(ids(&format!("DB at {url}")), vec!["url-password"]);
        // The last `@` ends the password.
        let url = ["postgres://app:", "a1@B2c3D4e5", "@db.invalid/app"].concat();
        assert_eq!(ids(&url), vec!["url-password"]);
    }

    #[test]
    fn ignores_url_without_a_real_password() {
        for text in [
            "postgres://user:password@db.invalid/app",
            "postgres://user:$DB_PASS1@db.invalid/app",
            "https://user:<token123>@host.invalid",
            "git clone ssh://git@host.invalid:2222/repo",
            "http://localhost:8080/@scope/package1",
            "url=http://localhost:8080,user=bob@host.invalid",
            "GET http://host.invalid:8096;client=alice@host.invalid",
            "see https://host.invalid/a and mail ops1:team22@host.invalid",
            "docker://alpine:3.20-slim@sha256:a1b2c3d4e5f6",
            "docker://debian:bookworm20241202@sha512:a1b2c3d4e5f6",
        ] {
            assert!(ids(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn detects_generated_value_of_ambiguous_names() {
        for name in [
            "AWS_SECRET_ACCESS_KEY=",
            "client_secret: ",
            "LAB_TOKEN=",
            "\"apikey\": \"",
            "export SMTP_PASS='",
            "db_passwd=",
            "passphrase: ",
        ] {
            assert_eq!(
                ids(&format!("{name}a1B2c3D4e5F6")),
                vec!["secret-assignment"],
                "{name}"
            );
        }
    }

    /// These names are everyday words in notes; a refusal here loses a memory.
    #[test]
    fn ignores_prose_and_settings_with_ambiguous_names() {
        for text in [
            "hook_context_max_tokens = 4000",
            "cancel_token = none",
            "The passphrase: ask the owner, it is in the vault.",
            "Set GH_TOKEN=$(pass show gh1) in the shell.",
            "csrf_token: generated per request, see section 12",
            "first_pass = compile is slow",
            "`access-token` files live in /run/user/1000",
            "LAB_TOKEN=your_token_123",
            "LAB_TOKEN=/run/secrets/a1b2c3d4e5",
            "HF_TOKEN=op://vault1/item/field",
            "vault_token=vault:kv2/lab",
            "client_secret: file:/etc/x1/secret",
            "NPM_TOKEN: env.NPM_TOKEN_V2",
            "GITHUB_TOKEN: secrets.GITHUB_TOKEN2",
            "refresh_token: 30d-lifetime",
            "passphrase: 1Password item",
            "LUKS passphrase: argon2id, slot 1",
            "passwd: sha512crypt hashes",
            "refresh_token: Uint8Array,",
            "LAB_TOKEN=op://Private/lab2server0001/token",
            "let auth_header_token = base64Encode(raw);",
            "max_tokens: 128k/200k",
            "hf_tokenizer = \"llama-3.1-8b\"",
            "vfio_passthrough=10de:2684,10de:2231",
            "db_pass_rate: 98.5%/week",
            "db_pass_rate: a1b2c3d4e5f6, without LAB_TOKEN",
            "first_pass = 1920x1080",
            "let first_token = tokens[0].clone();",
            "let end_token = parse_v2(line)?;",
        ] {
            assert!(ids(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn prompts_and_labels_count_fewer_assignments() {
        let ids = |findings: Vec<SecretFinding>| {
            findings
                .into_iter()
                .map(|finding| finding.detector_id)
                .collect::<Vec<_>>()
        };
        let ambiguous = "next_token: page2of10items";
        let clear = "password: hunter22";
        let token = ["glpat", "-a1B2c3D4e5F6g7H8i9J0"].concat();

        assert_eq!(ids(detect(ambiguous)), ["secret-assignment"]);
        assert!(detect_in_prompt(ambiguous).is_empty());
        assert_eq!(ids(detect_in_prompt(clear)), ["secret-assignment"]);
        assert!(detect_in_label(clear).is_empty());
        assert_eq!(ids(detect_in_prompt(&token)), ["service-token"]);
        assert_eq!(ids(detect_in_label(&token)), ["service-token"]);
    }

    /// Notes name token prefixes in prose, or show them with a placeholder.
    #[test]
    fn ignores_token_prefixes_in_prose() {
        for text in [
            "Rotate xoxb- tokens and sk-ant- keys every 90 days.",
            "The hf_hub_download_with_progress_bar_enabled flag is off.",
            "github_pat_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx1",
            "npm_config_registry_for_the_internal_mirror_host",
            "pypi-attestations-verification-of-release-artifacts",
            "hf_transfer-0.1.9-cp38-abi3-manylinux_2_17_x86_64.whl",
            "hf_xet-1.1.5-cp37-abi3-manylinux_2_17_x86_64.manylinux2014_x86_64.whl",
            "hf_xet-1.1.5-cp37-abi3-manylinux_2_28_aarch64.whl",
            "npm_package_dependencies_base64_arraybuffer=^1.0.2",
            "hf_mistral7b_quantized_q4_k_m.gguf",
            "github_pat_rotation_policy_document_for_2026q1_and_onwards",
            "dckr_pat_rotation_is_due_every_90_days",
            "Rejected xoxb-1a2b3c and glpat-2b3c4d5e as too short.",
        ] {
            assert!(ids(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn detects_asia_aws_prefix() {
        // `ASIA` temporary credentials must be caught alongside `AKIA`.
        let aws_key = ["ASIA", "ABCDEFGHIJKLMNOP"].concat();
        assert_eq!(ids(&aws_key), vec!["aws-access-key-id"]);
    }

    #[test]
    fn returns_sorted_findings_for_multiple_secrets() {
        // BTreeSet ordering makes the detector-id set deterministic and sorted.
        let text =
            "-----BEGIN OPENSSH PRIVATE KEY-----\ntoken ghp_abcdefghijklmnopqrstuvwxyz1234567890";
        assert_eq!(ids(text), vec!["github-token", "private-key"]);
    }

    #[test]
    fn ignores_twenty_char_token_without_aws_prefix() {
        // Exactly 20 chars but no `AKIA`/`ASIA` prefix must not match, so ordinary
        // tokens in notes stay unblocked.
        let token = "ZZZZABCDEFGHIJKLMNOP";
        assert_eq!(token.len(), 20);
        assert!(ids(token).is_empty());
    }

    #[test]
    fn ignores_short_github_token() {
        // `ghp_` prefix but below the >= 30 length floor.
        assert!(ids("token ghp_short").is_empty());
    }

    #[test]
    fn ignores_assignment_with_short_value() {
        // Sensitive key but value under the 8-char realism floor.
        assert!(ids("api_key = short").is_empty());
    }

    #[test]
    fn ignores_assignment_with_redaction_markers() {
        // Sensitive key paired with values that signal an intentional non-secret.
        assert!(ids("api_key = thisisredacted").is_empty());
        assert!(ids("api_key = <token>").is_empty());
        assert!(ids("api_key = your_token_here").is_empty());
    }

    #[test]
    fn ignores_private_key_marker_missing_closing_delimiter() {
        // Needs both the opening `-----BEGIN ` and the `PRIVATE KEY-----` tail.
        assert!(ids("-----BEGIN OPENSSH PRIVATE KEY").is_empty());
    }
}

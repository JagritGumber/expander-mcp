use serde::Serialize;
use std::collections::{HashMap, HashSet};

/// Longest `{{...}}` the scanner looks across, which keeps scanning linear in the prompt size.
const MAX_BRACES: usize = 256;

/// Maximum byte length of a named template parameter identifier.
pub const MAX_PARAM_NAME_LEN: usize = 64;

/// A named blank or parameter in a saved prompt.
///
/// Supported forms:
/// - `{{NAME}}` (UPPER_SNAKE_CASE): required blank
/// - `{{NAME?}}` (UPPER_SNAKE_CASE): optional blank
/// - `{{NAME=value}}` (UPPER_SNAKE_CASE): default value, optionally followed by `: hint`
/// - `{{name|default}}` (any valid ASCII identifier): named parameter with pipe default
/// - `{{name}}` (lowercase/mixed identifier): substituted when `name=value` is supplied or
///   when another `{{name|default}}` in the same prompt declares its default
///
/// Backslash escaping prevents expansion: `\{{...}}`, `\$1`..`\$9`, and `\$ARGUMENTS`
/// render literally, while even runs of backslashes (`\\{{NAME}}`, `\\$1`) emit literal
/// backslashes and still expand the following token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Placeholder {
    pub name: String,
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// A validation finding reported by [`validate_template`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TemplateIssue {
    pub token: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expansion {
    pub text: String,
    /// Blanks that received no value and have no default. They keep their original text,
    /// hint included, so the agent can fill them from context.
    pub unresolved: Vec<Placeholder>,
}

pub fn expand(prompt: &str, arguments: &str) -> Expansion {
    expand_with(prompt, arguments, &HashMap::new())
}

/// Expands `prompt` in a single pass, so substituted values are never expanded again.
/// `named` values (from MCP `prompts/get`) take precedence over `NAME=value` tokens.
pub fn expand_with(prompt: &str, arguments: &str, named: &HashMap<String, String>) -> Expansion {
    let parsed_tokens = tokenize_arguments(arguments);
    let mut values: HashMap<&str, &str> = parsed_tokens
        .iter()
        .filter_map(|token| token.named.as_ref().map(|(k, v)| (k.as_str(), v.as_str())))
        .collect();
    for (key, value) in named {
        values.insert(key.as_str(), value.as_str());
    }
    let blanks = Blanks::scan(prompt);

    let mut text = String::with_capacity(prompt.len());
    let mut unresolved = Vec::new();
    let mut reported = HashSet::new();
    let mut rest = prompt;
    while let Some(index) = rest.find(['\\', '$', '{']) {
        text.push_str(&rest[..index]);
        rest = &rest[index..];

        if rest.starts_with('\\') {
            if let Some((slashes, literal, after)) = scan_escape_run(rest) {
                for _ in 0..slashes {
                    text.push('\\');
                }
                text.push_str(literal);
                rest = after;
            } else {
                let slash_count = rest.bytes().take_while(|&b| b == b'\\').count();
                text.push_str(&rest[..slash_count]);
                rest = &rest[slash_count..];
            }
            continue;
        }

        if let Some(after) = strip_arguments_var(rest) {
            text.push_str(arguments);
            rest = after;
        } else if let Some(position) = positional_index(rest) {
            text.push_str(
                parsed_tokens
                    .get(position - 1)
                    .map(|token| token.raw.as_str())
                    .unwrap_or_default(),
            );
            rest = &rest[2..];
        } else if let Some((inner, after)) = braces(rest) {
            let whole = &rest[..rest.len() - after.len()];
            if inner == "args" {
                text.push_str(arguments);
            } else if let Some(blank) = parse(inner)
                .and_then(|parsed| blanks.get(&parsed.name))
                .or_else(|| blanks.get(inner))
            {
                match values
                    .get(blank.name.as_str())
                    .copied()
                    .or(blank.default.as_deref())
                {
                    Some(value) => text.push_str(value),
                    None => {
                        text.push_str(whole);
                        if reported.insert(blank.name.as_str()) {
                            unresolved.push(blank.clone());
                        }
                    }
                }
            } else if let Some(value) = values.get(inner).filter(|_| is_valid_param_name(inner)) {
                text.push_str(value);
            } else {
                // Not ours (for example `{{#each}}` or `{{color: "red"}}`): keep it and scan inside.
                text.push_str("{{");
                rest = &rest[2..];
                continue;
            }
            rest = after;
        } else {
            text.push_str(&rest[..1]);
            rest = &rest[1..];
        }
    }
    text.push_str(rest);

    Expansion { text, unresolved }
}

/// Every named blank in `prompt`, in first-appearance order. See [`Placeholder`].
pub fn placeholders(prompt: &str) -> Vec<Placeholder> {
    Blanks::scan(prompt).list
}

/// The positional forms `prompt` uses, such as `$1` or `$ARGUMENTS`, in first-appearance order.
/// Text inside a blank, such as a default of `$1`, and escaped tokens such as `\$1` are literal
/// and not counted.
pub fn positional(prompt: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut rest = prompt;
    while let Some(index) = rest.find(['\\', '$', '{']) {
        rest = &rest[index..];
        if rest.starts_with('\\') {
            if let Some((_, _, after)) = scan_escape_run(rest) {
                rest = after;
            } else {
                let slash_count = rest.bytes().take_while(|&b| b == b'\\').count();
                rest = &rest[slash_count..];
            }
            continue;
        }
        let (form, skip) = if strip_arguments_var(rest).is_some() {
            (Some("$ARGUMENTS".to_string()), "$ARGUMENTS".len())
        } else if let Some(position) = positional_index(rest) {
            (Some(format!("${position}")), 2)
        } else if let Some((inner, after)) =
            braces(rest).filter(|(inner, _)| *inner == "args" || parse(inner).is_some())
        {
            let form = (inner == "args").then(|| "{{args}}".to_string());
            (form, rest.len() - after.len())
        } else {
            (None, 1)
        };
        if let Some(form) = form.filter(|form| !found.contains(form)) {
            found.push(form);
        }
        rest = &rest[skip..];
    }
    found
}

/// Validates template syntax for reserved parameter misuse, malformed pipe-default expressions,
/// and conflicting defaults for the same parameter name. Returns an empty list for valid prompts.
pub fn validate_template(prompt: &str) -> Vec<TemplateIssue> {
    let mut issues = Vec::new();
    let mut defaults: HashMap<String, String> = HashMap::new();
    let mut rest = prompt;

    while let Some(index) = rest.find(['\\', '{']) {
        rest = &rest[index..];
        if rest.starts_with('\\') {
            if let Some((_, _, after)) = scan_escape_run(rest) {
                rest = after;
            } else {
                let slash_count = rest.bytes().take_while(|&b| b == b'\\').count();
                rest = &rest[slash_count..];
            }
            continue;
        }
        match braces(rest) {
            Some((inner, after)) => {
                let token = &rest[..rest.len() - after.len()];
                if let Some(blank) = parse(inner) {
                    if let Some(default) = blank.default {
                        match defaults.get(&blank.name) {
                            Some(previous) if previous != &default => {
                                issues.push(TemplateIssue {
                                    token: token.to_string(),
                                    message: format!(
                                        "parameter '{}' has conflicting defaults ('{previous}' vs '{default}')",
                                        blank.name
                                    ),
                                });
                            }
                            None => {
                                defaults.insert(blank.name, default);
                            }
                            _ => {}
                        }
                    }
                    rest = after;
                } else if let Some((raw_name, _)) = inner.split_once('|') {
                    // Only flag pipe expressions that do not look like JSX/template blocks.
                    if !raw_name.contains(':') && !raw_name.contains('=') {
                        let message = if raw_name.trim() == "args" {
                            "parameter name 'args' is reserved for full argument expansion"
                                .to_string()
                        } else {
                            format!(
                                "invalid named parameter '{raw_name}' (must start with an ASCII letter and contain only letters, digits, or '_', max {MAX_PARAM_NAME_LEN} chars)"
                            )
                        };
                        issues.push(TemplateIssue {
                            token: token.to_string(),
                            message,
                        });
                    }
                    rest = after;
                } else if is_reserved_args_modifier(inner) {
                    issues.push(TemplateIssue {
                        token: token.to_string(),
                        message: "parameter name 'args' is reserved for full argument expansion"
                            .to_string(),
                    });
                    rest = after;
                } else {
                    rest = &rest[2..];
                }
            }
            None => rest = &rest[1..],
        }
    }

    issues
}

/// Blanks merged by name: the first default and hint win, and a name is required when some
/// use of it is required and no use gives it a default.
struct Blanks {
    list: Vec<Placeholder>,
    index: HashMap<String, usize>,
}

impl Blanks {
    fn scan(prompt: &str) -> Self {
        let mut blanks = Self {
            list: Vec::new(),
            index: HashMap::new(),
        };
        let mut rest = prompt;
        while let Some(index) = rest.find(['\\', '{']) {
            rest = &rest[index..];
            if rest.starts_with('\\') {
                if let Some((_, _, after)) = scan_escape_run(rest) {
                    rest = after;
                } else {
                    let slash_count = rest.bytes().take_while(|&b| b == b'\\').count();
                    rest = &rest[slash_count..];
                }
                continue;
            }
            // Step exactly as `expand_with` does, so both agree on what is a blank.
            match braces(rest) {
                Some((inner, after)) => match parse(inner) {
                    Some(blank) => {
                        blanks.merge(blank);
                        rest = after;
                    }
                    None => rest = &rest[2..],
                },
                None => rest = &rest[1..],
            }
        }
        blanks
    }

    fn merge(&mut self, blank: Placeholder) {
        match self.index.get(&blank.name) {
            Some(&position) => {
                let known = &mut self.list[position];
                known.default = known.default.take().or(blank.default);
                known.hint = known.hint.take().or(blank.hint);
                known.required = (known.required || blank.required) && known.default.is_none();
            }
            None => {
                self.index.insert(blank.name.clone(), self.list.len());
                self.list.push(blank);
            }
        }
    }

    fn get(&self, name: &str) -> Option<&Placeholder> {
        self.index.get(name).map(|&position| &self.list[position])
    }
}

/// Inspects a leading run of backslashes when immediately followed by an expandable token
/// (`{{`, `$ARGUMENTS`, or `$1`..`$9`).
///
/// An odd run escapes the following token prefix; an even run emits half as many literal
/// backslashes and lets the following token expand normally.
fn scan_escape_run(rest: &str) -> Option<(usize, &str, &str)> {
    let slash_count = rest.bytes().take_while(|&b| b == b'\\').count();
    if slash_count == 0 {
        return None;
    }
    let after_slashes = &rest[slash_count..];
    let literal_prefix_len = if after_slashes.starts_with("{{") {
        2
    } else if strip_arguments_var(after_slashes).is_some()
        || positional_index(after_slashes).is_some()
    {
        1
    } else {
        return None;
    };
    if slash_count % 2 == 1 {
        Some((
            slash_count / 2,
            &after_slashes[..literal_prefix_len],
            &after_slashes[literal_prefix_len..],
        ))
    } else {
        Some((slash_count / 2, "", after_slashes))
    }
}

fn is_reserved_args_modifier(inner: &str) -> bool {
    matches!(
        inner
            .strip_prefix("args")
            .and_then(|rest| rest.chars().next()),
        Some('=' | '?' | ':' | '|')
    )
}

fn strip_arguments_var(text: &str) -> Option<&str> {
    let after = text.strip_prefix("$ARGUMENTS")?;
    let next = after.as_bytes().first();
    if matches!(next, Some(b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_')) {
        None
    } else {
        Some(after)
    }
}

fn positional_index(text: &str) -> Option<usize> {
    match text.as_bytes() {
        [b'$', digit @ b'1'..=b'9', rest @ ..] if !matches!(rest.first(), Some(b'0'..=b'9')) => {
            Some(usize::from(digit - b'0'))
        }
        _ => None,
    }
}

struct ParsedToken {
    raw: String,
    named: Option<(String, String)>,
}

/// Splits an invocation argument string into positional tokens and `KEY=value` pairs.
/// Supports quoted positional values (`"two words"`) and quoted named values
/// (`KEY="value with spaces"` or `KEY='value with spaces'`). Apostrophes inside unquoted
/// words (such as `don't`) and unclosed quotes are kept literally.
fn tokenize_arguments(input: &str) -> Vec<ParsedToken> {
    let mut tokens = Vec::new();
    let mut rest = input;

    while let Some(offset) = rest.find(|ch: char| !ch.is_whitespace()) {
        rest = &rest[offset..];

        // Case 1: Leading quote for a quoted positional argument.
        if let Some(quote) = rest.chars().next().filter(|ch| matches!(ch, '"' | '\'')) {
            if let Some((value, after)) = scan_quoted(&rest[1..], quote) {
                tokens.push(ParsedToken {
                    raw: value,
                    named: None,
                });
                rest = after;
                continue;
            }
        }

        // Case 2: KEY="value with spaces" or KEY='value with spaces'.
        let plain_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let plain_slice = &rest[..plain_end];
        if let Some((key, after_eq)) = plain_slice.split_once('=') {
            if is_valid_param_name(key) {
                if let Some(quote) = after_eq
                    .chars()
                    .next()
                    .filter(|ch| matches!(ch, '"' | '\''))
                {
                    let quote_start = key.len() + 2;
                    if let Some((value, after)) = scan_quoted(&rest[quote_start..], quote) {
                        tokens.push(ParsedToken {
                            raw: format!("{key}={value}"),
                            named: Some((key.to_string(), value)),
                        });
                        rest = after;
                        continue;
                    }
                }
            }
        }

        // Case 3: Plain whitespace-delimited token.
        let named = plain_slice
            .split_once('=')
            .filter(|(key, _)| is_valid_param_name(key))
            .map(|(key, value)| (key.to_string(), value.to_string()));
        tokens.push(ParsedToken {
            raw: plain_slice.to_string(),
            named,
        });
        rest = &rest[plain_end..];
    }

    tokens
}

/// Scans after an opening quote until the matching closing quote followed by whitespace or EOF.
/// Inside double quotes, `\"` and `\\` are unescaped. Returns `None` if unclosed or not
/// terminated on a token boundary.
fn scan_quoted(input: &str, quote: char) -> Option<(String, &str)> {
    let mut value = String::new();
    let mut chars = input.char_indices();
    while let Some((index, ch)) = chars.next() {
        if quote == '"' && ch == '\\' {
            if let Some((_, escaped @ ('"' | '\\'))) = chars.clone().next() {
                chars.next();
                value.push(escaped);
                continue;
            }
        }
        if ch == quote {
            let after = &input[index + ch.len_utf8()..];
            if after.is_empty() || after.starts_with(char::is_whitespace) {
                return Some((value, after));
            }
            return None;
        }
        value.push(ch);
    }
    None
}

/// Splits `{{inner}}rest` into `inner` and `rest`. The search stops at a newline, at the next
/// `{{`, or after `MAX_BRACES` bytes, so no part of the prompt is scanned more than a bounded
/// number of times.
fn braces(text: &str) -> Option<(&str, &str)> {
    let body = text.strip_prefix("{{")?;
    let bytes = body.as_bytes();
    for index in 0..bytes.len().min(MAX_BRACES) {
        match (bytes[index], bytes.get(index + 1)) {
            (b'\n' | b'\r', _) | (b'{', Some(b'{')) => return None,
            (b'}', Some(b'}')) => return Some((&body[..index], &body[index + 2..])),
            _ => {}
        }
    }
    None
}

fn parse(inner: &str) -> Option<Placeholder> {
    if let Some((raw_name, default)) = inner.split_once('|') {
        if is_valid_param_name(raw_name) {
            return Some(Placeholder {
                name: raw_name.to_string(),
                required: false,
                default: Some(default.to_string()),
                hint: None,
            });
        }
    }

    let (spec, hint) = match inner.split_once(':') {
        Some((spec, hint)) => (spec, Some(hint.trim()).filter(|hint| !hint.is_empty())),
        None => (inner, None),
    };
    let (head, default) = match spec.split_once('=') {
        Some((head, default)) => (head, Some(default.trim().to_string())),
        None => (spec, None),
    };
    let head = head.trim_end();
    let (name, optional) = match head.strip_suffix('?') {
        Some(name) => (name, true),
        None => (head, false),
    };
    is_blank_name(name).then(|| Placeholder {
        name: name.to_string(),
        required: !optional && default.is_none(),
        default,
        hint: hint.map(str::to_string),
    })
}

/// UPPER_SNAKE_CASE, which keeps code such as JSX, Jinja, or Vue templates out of reach.
fn is_blank_name(name: &str) -> bool {
    if name.len() > MAX_PARAM_NAME_LEN {
        return false;
    }
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_uppercase())
        && characters.all(|character| {
            character.is_ascii_uppercase() || character.is_ascii_digit() || character == '_'
        })
}

/// Valid named parameter identifier accepted in `{{name|default}}`, `{{name}}` substitution,
/// and `name=value` invocation arguments.
pub fn is_valid_param_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_PARAM_NAME_LEN || name == "args" {
        return false;
    }
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank(name: &str, required: bool, default: Option<&str>, hint: Option<&str>) -> Placeholder {
        Placeholder {
            name: name.into(),
            required,
            default: default.map(Into::into),
            hint: hint.map(Into::into),
        }
    }

    #[test]
    fn expands_whole_positional_and_named_arguments() {
        let prompt = "Whole={{args}} first=$1 second=$2 focus={{FOCUS}}";
        let expansion = expand(prompt, "alpha beta FOCUS=security");
        assert_eq!(
            expansion.text,
            "Whole=alpha beta FOCUS=security first=alpha second=beta focus=security"
        );
        assert!(expansion.unresolved.is_empty());
    }

    #[test]
    fn leaves_plain_prompts_unchanged() {
        assert_eq!(
            expand("Review this carefully.", "").text,
            "Review this carefully."
        );
    }

    #[test]
    fn reads_required_optional_default_and_hint_markers() {
        let prompt = "Review {{FILE: the file or diff to review}} for {{FOCUS=security}}. {{NOTES?}} {{LENS = speed : what to optimise}}";
        assert_eq!(
            placeholders(prompt),
            vec![
                blank("FILE", true, None, Some("the file or diff to review")),
                blank("FOCUS", false, Some("security"), None),
                blank("NOTES", false, None, None),
                blank("LENS", false, Some("speed"), Some("what to optimise")),
            ]
        );
    }

    #[test]
    fn reports_unfilled_blanks_and_keeps_their_text() {
        let expansion = expand(
            "Review {{FILE: what to review}} for {{FOCUS=security}}. {{NOTES?}}",
            "",
        );
        assert_eq!(
            expansion.text,
            "Review {{FILE: what to review}} for security. {{NOTES?}}"
        );
        assert_eq!(
            expansion.unresolved,
            vec![
                blank("FILE", true, None, Some("what to review")),
                blank("NOTES", false, None, None),
            ]
        );
    }

    #[test]
    fn supplied_values_override_defaults() {
        let expansion = expand("Focus on {{FOCUS=security}}.", "FOCUS=speed");
        assert_eq!(expansion.text, "Focus on speed.");
    }

    #[test]
    fn named_values_take_precedence_over_tokens() {
        let named = HashMap::from([("FILE".to_string(), "src/auth.rs and tests".to_string())]);
        let expansion = expand_with("Review {{FILE}}.", "FILE=other.rs", &named);
        assert_eq!(expansion.text, "Review src/auth.rs and tests.");
    }

    #[test]
    fn a_blank_used_twice_is_reported_once() {
        let expansion = expand("{{FILE?}} then {{FILE: the file}}", "");
        assert_eq!(
            expansion.unresolved,
            vec![blank("FILE", true, None, Some("the file"))]
        );
    }

    #[test]
    fn substituted_values_are_not_expanded_again() {
        let expansion = expand("Say {{WORD}} and $2.", "WORD=$1 tail");
        assert_eq!(expansion.text, "Say $1 and tail.");
    }

    #[test]
    fn keeps_braces_that_are_not_blanks() {
        let prompt = "{{#each items}} {{ title }} {{ args }} {{ FOCUS=x }} {{a-b}} {{X\n}} $1";
        assert_eq!(
            expand(prompt, "one").text,
            "{{#each items}} {{ title }} {{ args }} {{ FOCUS=x }} {{a-b}} {{X\n}} one"
        );
        assert!(placeholders(prompt).is_empty());
    }

    #[test]
    fn lists_positional_forms_once_each() {
        assert_eq!(
            positional("$2 then $1, $2 again, $ARGUMENTS and {{args}} but not {{NAME}} or $0"),
            vec!["$2", "$1", "$ARGUMENTS", "{{args}}"]
        );
    }

    #[test]
    fn code_and_template_text_in_old_prompts_is_untouched() {
        // Outputs recorded from 0.2.0 for the same prompts and arguments.
        for (prompt, arguments, expected) in [
            (
                r#"<div style={{color: "red"}}>"#,
                "",
                r#"<div style={{color: "red"}}>"#,
            ),
            (
                "Hello {{customer_name}}, order {{order_id}}",
                "",
                "Hello {{customer_name}}, order {{order_id}}",
            ),
            ("Hello {{customer_name}}", "customer_name=Ana", "Hello Ana"),
            (
                "{{a=b}} {{width:100}} {{ title }}",
                "",
                "{{a=b}} {{width:100}} {{ title }}",
            ),
            (
                "{{#each items}}{{this}}{{/each}}",
                "",
                "{{#each items}}{{this}}{{/each}}",
            ),
        ] {
            let expansion = expand(prompt, arguments);
            assert_eq!(expansion.text, expected, "prompt: {prompt}");
            assert!(expansion.unresolved.is_empty(), "prompt: {prompt}");
            assert!(placeholders(prompt).is_empty(), "prompt: {prompt}");
        }
    }

    #[test]
    fn a_default_applies_everywhere_the_name_is_used() {
        let expansion = expand("Focus on {{FOCUS=security}}. Again: {{FOCUS}}.", "");
        assert_eq!(expansion.text, "Focus on security. Again: security.");
        assert!(expansion.unresolved.is_empty());
        assert_eq!(
            placeholders("{{FOCUS}} {{FOCUS=security}}"),
            vec![blank("FOCUS", false, Some("security"), None)]
        );
    }

    #[test]
    fn defaults_are_literal_and_not_positional_forms() {
        assert!(positional("Review {{FILE=$1}} now.").is_empty());
        assert_eq!(
            expand("Review {{FILE=$1}} now.", "a.rs").text,
            "Review $1 now."
        );
    }

    #[test]
    fn scanning_stays_linear_on_pathological_prompts() {
        let started = std::time::Instant::now();
        for prompt in [
            "{{".repeat(200_000),
            "{{x\n".repeat(100_000),
            (0..40_000)
                .map(|i| format!("{{{{N{i}}}}} "))
                .collect::<String>(),
        ] {
            let expansion = expand(&prompt, "");
            assert!(expansion.text.len() >= prompt.len() / 2);
            placeholders(&prompt);
        }
        assert!(
            started.elapsed().as_secs() < 3,
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn ignores_multidigit_dollar_amounts_and_arguments_prefixes() {
        let prompt = "Budget is $100 and $10, var is $ARGUMENTS_EXTRA, real are $1 and $ARGUMENTS.";
        assert_eq!(positional(prompt), vec!["$1", "$ARGUMENTS"]);
        let expansion = expand(prompt, "alpha");
        assert_eq!(
            expansion.text,
            "Budget is $100 and $10, var is $ARGUMENTS_EXTRA, real are alpha and alpha."
        );
    }

    #[test]
    fn supports_quoted_named_and_positional_arguments() {
        let prompt = "File={{FILE}} Focus={{FOCUS}} First=$1 Second=$2 Raw={{args}}";
        let args = r#""two words" FILE="src/my file.rs" FOCUS='error handling'"#;
        let expansion = expand(prompt, args);
        assert_eq!(
            expansion.text,
            format!(
                "File=src/my file.rs Focus=error handling First=two words Second=FILE=src/my file.rs Raw={args}"
            )
        );
        assert!(expansion.unresolved.is_empty());

        let escaped = expand("Say {{MSG}}.", r#"MSG="hello \"world\" \\ end""#);
        assert_eq!(escaped.text, r#"Say hello "world" \ end."#);
    }

    #[test]
    fn preserves_apostrophes_and_falls_back_on_unclosed_quotes() {
        let apostrophe = expand("Check $1 $2.", "don't break");
        assert_eq!(apostrophe.text, "Check don't break.");

        let unclosed = expand("Focus={{FOCUS}} Next=$2", r#"FOCUS="unclosed tail"#);
        assert_eq!(unclosed.text, r#"Focus="unclosed Next=tail"#);

        let cleared = expand("Focus={{FOCUS=security}}.", r#"FOCUS="""#);
        assert_eq!(cleared.text, "Focus=.");
    }

    #[test]
    fn handles_crlf_empty_defaults_and_equals_in_defaults() {
        assert!(placeholders("{{NAME\r\n}}").is_empty());
        assert_eq!(expand("{{NAME\r\n}}", "NAME=x").text, "{{NAME\r\n}}");

        assert_eq!(
            placeholders("{{EMPTY=}} {{EXPR=a=b: equation}}"),
            vec![
                blank("EMPTY", false, Some(""), None),
                blank("EXPR", false, Some("a=b"), Some("equation")),
            ]
        );
        assert_eq!(expand("{{EMPTY=}}|{{EXPR=a=b}}", "").text, "|a=b");
    }

    #[test]
    fn expands_named_pipe_default_parameters_alongside_positional_args() {
        let prompt = "Deploy {{service}} to {{env|staging}} (target={{env}}) at {{url|http://localhost:8080}} with $1 and {{FOCUS|security}}.";
        assert_eq!(
            placeholders(prompt),
            vec![
                blank("env", false, Some("staging"), None),
                blank("url", false, Some("http://localhost:8080"), None),
                blank("FOCUS", false, Some("security"), None),
            ]
        );
        assert_eq!(positional(prompt), vec!["$1"]);

        let defaults = expand(prompt, "canary service=billing");
        assert_eq!(
            defaults.text,
            "Deploy billing to staging (target=staging) at http://localhost:8080 with canary and security."
        );
        assert!(defaults.unresolved.is_empty());

        let overridden = expand(
            prompt,
            r#"release service=auth env=production url="https://api.example.com:443" FOCUS='rate limits'"#,
        );
        assert_eq!(
            overridden.text,
            "Deploy auth to production (target=production) at https://api.example.com:443 with release and rate limits."
        );
        assert!(overridden.unresolved.is_empty());

        // Empty defaults and embedded pipe characters stay intact.
        assert_eq!(
            expand("A={{opt|}} B={{pat|foo|bar}}", "").text,
            "A= B=foo|bar"
        );
        assert_eq!(expand("A={{opt|}}", "opt=yes").text, "A=yes");

        // Pipe defaults do not re-expand positional forms.
        assert!(positional("Review {{file|$1}} now.").is_empty());
        assert_eq!(
            expand("Review {{file|$1}} now.", "alpha.rs").text,
            "Review $1 now."
        );

        // Pipe inside existing UPPER_SNAKE_CASE hint or = default still parses cleanly.
        assert_eq!(
            placeholders("{{FILE: choose a | b}} {{EXPR=a|b}}"),
            vec![
                blank("FILE", true, None, Some("choose a | b")),
                blank("EXPR", false, Some("a|b"), None),
            ]
        );
    }

    #[test]
    fn strict_backslash_escaping_for_braces_and_positional_tokens() {
        let prompt = r"Literal \{{FILE}} \{{env|staging}} \{{args}} \$1 \$ARGUMENTS; real {{env|staging}} $1; slash \\{{env|staging}} \\$1; keep C:\Users\name \d+ \$100.";
        assert_eq!(
            placeholders(prompt),
            vec![blank("env", false, Some("staging"), None)]
        );
        assert_eq!(positional(prompt), vec!["$1"]);

        let expanded = expand(prompt, "alpha env=prod");
        assert_eq!(
            expanded.text,
            r"Literal {{FILE}} {{env|staging}} {{args}} $1 $ARGUMENTS; real prod alpha; slash \prod \alpha; keep C:\Users\name \d+ \$100."
        );
        assert!(expanded.unresolved.is_empty());

        // Triple backslash emits one literal backslash and escapes the token.
        assert_eq!(
            expand(r"\\\{{env|staging}} \\\$1", "one env=prod").text,
            r"\{{env|staging}} \$1"
        );
        // Quadruple backslash emits two literal backslashes and expands the token.
        assert_eq!(
            expand(r"\\\\{{env|staging}} \\\\$1", "one env=prod").text,
            r"\\prod \\one"
        );
    }

    #[test]
    fn validates_param_names_and_template_syntax_strictly() {
        assert!(is_valid_param_name("env"));
        assert!(is_valid_param_name("FILE_1"));
        assert!(is_valid_param_name("targetEnv"));
        assert!(is_valid_param_name(&"a".repeat(MAX_PARAM_NAME_LEN)));

        for invalid in [
            "",
            "args",
            "123",
            "1env",
            "_leading",
            "bad-name",
            "has space",
            &"a".repeat(MAX_PARAM_NAME_LEN + 1),
        ] {
            assert!(
                !is_valid_param_name(invalid),
                "expected '{invalid}' to be rejected"
            );
        }

        // Valid prompts produce zero issues, including JSX/Handlebars and escaped tokens.
        assert!(
            validate_template(
                r#"Review {{FILE}} for {{focus|security}} and {{focus}}. \{{bad-name|x}} <div style={{color: "red"}}>"#
            )
            .is_empty()
        );

        // Invalid pipe names, reserved args modifiers, and conflicting defaults are caught.
        let issues = validate_template(
            "{{args|fallback}} {{args=bad}} {{123|num}} {{bad-name|dash}} {{|empty}} {{env|dev}} {{env|prod}}",
        );
        assert_eq!(issues.len(), 6, "issues: {issues:?}");
        assert!(issues[0].message.contains("reserved"));
        assert!(issues[1].message.contains("reserved"));
        assert!(issues[2].message.contains("invalid named parameter"));
        assert!(issues[3].message.contains("invalid named parameter"));
        assert!(issues[4].message.contains("invalid named parameter"));
        assert!(issues[5].message.contains("conflicting defaults"));
    }
}

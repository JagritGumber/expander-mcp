use crate::store::PromptStore;
use crate::template::{self, MAX_INCLUDE_DEPTH, Placeholder};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;

/// Severity of a prompt parameter validation issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationSeverity {
    Error,
    Warning,
}

/// Supported parameter value type constraints for dry-run validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamType {
    String,
    NonEmpty,
    Int,
    Uint,
    PositiveInt,
    Float,
    Bool,
    Json,
    Url,
    Enum(Vec<String>),
}

impl ParamType {
    /// Parses a type constraint specification such as `int`, `uint`, `positive_int`, `float`,
    /// `bool`, `json`, `url`, `non_empty`, `string`, or `enum(a,b,c)`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        match lower.as_str() {
            "string" | "str" => Ok(Self::String),
            "non_empty" | "non-empty" | "nonempty" => Ok(Self::NonEmpty),
            "int" | "integer" | "i64" => Ok(Self::Int),
            "uint" | "u64" => Ok(Self::Uint),
            "positive_int" | "positive-int" | "pos_int" => Ok(Self::PositiveInt),
            "float" | "number" | "f64" => Ok(Self::Float),
            "bool" | "boolean" => Ok(Self::Bool),
            "json" => Ok(Self::Json),
            "url" => Ok(Self::Url),
            _ => {
                let inner = strip_prefix_ignore_ascii_case(trimmed, "enum(")
                    .or_else(|| strip_prefix_ignore_ascii_case(trimmed, "oneof("))
                    .and_then(|rest| rest.strip_suffix(')'));
                if let Some(list) = inner {
                    let choices: Vec<String> = list
                        .split(',')
                        .map(str::trim)
                        .filter(|item| !item.is_empty())
                        .map(str::to_string)
                        .collect();
                    if choices.is_empty() {
                        return Err(format!(
                            "invalid enum constraint '{raw}': must list at least one non-empty choice"
                        ));
                    }
                    return Ok(Self::Enum(choices));
                }
                Err(format!(
                    "unknown parameter type constraint '{raw}' (expected string, non_empty, int, uint, positive_int, float, bool, json, url, or enum(a,b))"
                ))
            }
        }
    }

    /// Checks whether `value` satisfies this type constraint.
    pub fn matches(&self, value: &str) -> bool {
        match self {
            Self::String => true,
            Self::NonEmpty => !value.trim().is_empty(),
            Self::Int => value.parse::<i64>().is_ok(),
            Self::Uint => value.parse::<u64>().is_ok(),
            Self::PositiveInt => value.parse::<u64>().is_ok_and(|n| n >= 1),
            Self::Float => value.parse::<f64>().is_ok_and(|n| n.is_finite()),
            Self::Bool => matches!(
                value.to_ascii_lowercase().as_str(),
                "true" | "false" | "1" | "0" | "yes" | "no"
            ),
            Self::Json => serde_json::from_str::<serde_json::Value>(value).is_ok(),
            Self::Url => {
                let rest = value
                    .strip_prefix("https://")
                    .or_else(|| value.strip_prefix("http://"));
                rest.is_some_and(|tail| {
                    !tail.is_empty()
                        && !tail.starts_with('/')
                        && !tail.chars().any(char::is_whitespace)
                })
            }
            Self::Enum(choices) => choices.iter().any(|choice| choice == value),
        }
    }
}

impl fmt::Display for ParamType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::String => write!(f, "string"),
            Self::NonEmpty => write!(f, "non_empty"),
            Self::Int => write!(f, "int"),
            Self::Uint => write!(f, "uint"),
            Self::PositiveInt => write!(f, "positive_int"),
            Self::Float => write!(f, "float"),
            Self::Bool => write!(f, "bool"),
            Self::Json => write!(f, "json"),
            Self::Url => write!(f, "url"),
            Self::Enum(choices) => write!(f, "enum({})", choices.join(",")),
        }
    }
}

/// Options controlling dry-run prompt parameter validation.
#[derive(Debug, Clone)]
pub struct ValidateOptions<'a> {
    pub name: &'a str,
    pub arguments: &'a str,
    pub named: &'a HashMap<String, String>,
    pub types: &'a BTreeMap<String, String>,
    pub strict: bool,
}

/// One diagnostic finding reported during prompt validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationIssue {
    pub code: &'static str,
    pub severity: ValidationSeverity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameter: Option<String>,
    pub message: String,
}

/// Deterministic dry-run validation report for a prompt and invocation arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationReport {
    pub name: String,
    pub valid: bool,
    pub strict: bool,
    pub errors: usize,
    pub warnings: usize,
    pub missing_required: Vec<String>,
    pub missing_positional: Vec<String>,
    pub unused_arguments: Vec<String>,
    pub missing_includes: Vec<String>,
    pub issues: Vec<ValidationIssue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dry_run_rendered: Option<String>,
}

/// Parses a `KEY=TYPE` CLI flag value into `(key, type_spec)`.
pub fn parse_type_flag(raw: &str) -> Result<(String, String), String> {
    let Some((key, spec)) = raw.split_once('=') else {
        return Err(format!(
            "invalid --type constraint '{raw}' (expected KEY=TYPE)"
        ));
    };
    let key = key.trim();
    if !template::is_valid_param_name(key) {
        return Err(format!("invalid parameter name '{key}' in --type '{raw}'"));
    }
    let _ = ParamType::parse(spec)?;
    Ok((key.to_string(), spec.trim().to_string()))
}

/// Dry-run validates a saved prompt's includes, required parameters, unused extra arguments,
/// and type or empty value constraints without mutating storage.
pub fn validate_prompt(
    store: &PromptStore,
    options: &ValidateOptions<'_>,
) -> Result<ValidationReport, String> {
    let doc = store.get_document(options.name)?;

    // Parse explicit type constraints up front so invalid specs fail cleanly.
    let mut explicit_types: BTreeMap<String, ParamType> = BTreeMap::new();
    for (key, spec) in options.types {
        if !template::is_valid_param_name(key) {
            return Err(format!("invalid parameter name '{key}' in type constraint"));
        }
        explicit_types.insert(key.clone(), ParamType::parse(spec)?);
    }

    let mut issues: Vec<ValidationIssue> = Vec::new();
    let mut missing_includes_set: BTreeSet<String> = BTreeSet::new();

    // 1. Walk direct and transitive includes to report missing targets, invalid directives,
    //    cycles, and max depth violations.
    let mut stack = vec![options.name.to_string()];
    let mut seen_cycles: HashSet<String> = HashSet::new();
    let mut seen_depth: HashSet<String> = HashSet::new();
    walk_includes(
        store,
        options.name,
        &doc.body,
        0,
        &mut stack,
        &mut missing_includes_set,
        &mut seen_cycles,
        &mut seen_depth,
        &mut issues,
    );

    let (effective_body, can_dry_run) = match store.resolve_body(options.name) {
        Ok(resolved) => (resolved, true),
        Err(error) => {
            if !issues.iter().any(|issue| {
                matches!(
                    issue.code,
                    "missing_include"
                        | "invalid_include"
                        | "include_cycle"
                        | "include_depth_exceeded"
                )
            }) {
                issues.push(ValidationIssue {
                    code: "include_error",
                    severity: ValidationSeverity::Error,
                    parameter: None,
                    message: error,
                });
            }
            (doc.body.clone(), false)
        }
    };

    // 2. Check template syntax issues on the effective body (conflicting defaults, reserved args).
    for template_issue in template::validate_template(&effective_body) {
        if template_issue
            .message
            .starts_with("invalid include directive")
        {
            continue;
        }
        let severity = if template_issue.message.contains("conflicting defaults") {
            ValidationSeverity::Warning
        } else {
            ValidationSeverity::Error
        };
        let code = if severity == ValidationSeverity::Warning {
            "conflicting_default"
        } else {
            "template_syntax"
        };
        issues.push(ValidationIssue {
            code,
            severity,
            parameter: None,
            message: format!("{}: {}", template_issue.token, template_issue.message),
        });
    }

    // 3. Collect expected named and positional parameters.
    let placeholders = template::placeholders(&effective_body);
    let placeholder_map: HashMap<&str, &Placeholder> = placeholders
        .iter()
        .map(|ph| (ph.name.as_str(), ph))
        .collect();
    let bare_params = template::bare_named_parameters(&effective_body);

    let mut known_named: HashSet<&str> = placeholders.iter().map(|ph| ph.name.as_str()).collect();
    for bare in &bare_params {
        known_named.insert(bare.as_str());
    }

    let positional_forms = template::positional(&effective_body);
    let uses_all_args = positional_forms
        .iter()
        .any(|form| form == "$ARGUMENTS" || form == "{{args}}");
    let used_positions: BTreeSet<usize> = positional_forms
        .iter()
        .filter_map(|form| form.strip_prefix('$')?.parse::<usize>().ok())
        .collect();

    // 4. Tokenize invocation arguments using the exact same tokenizer as template expansion.
    let parsed_tokens = template::tokenize_arguments(options.arguments);
    let mut supplied_named: BTreeMap<String, String> = BTreeMap::new();
    for token in &parsed_tokens {
        if let Some((key, value)) = &token.named {
            supplied_named.insert(key.clone(), value.clone());
        }
    }

    let mut sorted_named_keys: Vec<&String> = options.named.keys().collect();
    sorted_named_keys.sort();
    for key in &sorted_named_keys {
        if !template::is_valid_param_name(key) {
            issues.push(ValidationIssue {
                code: "invalid_parameter_name",
                severity: ValidationSeverity::Error,
                parameter: Some((*key).clone()),
                message: format!("supplied parameter name '{key}' is not a valid identifier"),
            });
            continue;
        }
        if let Some(value) = options.named.get(*key) {
            supplied_named.insert((*key).clone(), value.clone());
        }
    }

    // 5. Check required named parameters and empty value constraints.
    let mut missing_required = Vec::new();
    let mut empty_required_params: HashSet<String> = HashSet::new();

    for ph in &placeholders {
        match supplied_named.get(&ph.name) {
            None => {
                if ph.required {
                    missing_required.push(ph.name.clone());
                    issues.push(ValidationIssue {
                        code: "missing_required_parameter",
                        severity: ValidationSeverity::Error,
                        parameter: Some(ph.name.clone()),
                        message: format!("required parameter '{}' is missing", ph.name),
                    });
                }
            }
            Some(value) => {
                if value.trim().is_empty() {
                    if ph.required {
                        empty_required_params.insert(ph.name.clone());
                        issues.push(ValidationIssue {
                            code: "empty_required_value",
                            severity: ValidationSeverity::Error,
                            parameter: Some(ph.name.clone()),
                            message: format!("required parameter '{}' cannot be empty", ph.name),
                        });
                    } else {
                        issues.push(ValidationIssue {
                            code: "empty_value",
                            severity: ValidationSeverity::Warning,
                            parameter: Some(ph.name.clone()),
                            message: format!("parameter '{}' was given an empty value", ph.name),
                        });
                    }
                }
            }
        }
    }

    // Also warn when a bare lowercase {{param}} receives an empty value.
    for bare in &bare_params {
        if let Some(value) = supplied_named.get(bare) {
            if value.trim().is_empty() {
                issues.push(ValidationIssue {
                    code: "empty_value",
                    severity: ValidationSeverity::Warning,
                    parameter: Some(bare.clone()),
                    message: format!("parameter '{bare}' was given an empty value"),
                });
            }
        }
    }

    // 6. Check required positional arguments ($1..$9).
    let mut missing_positional = Vec::new();
    for &pos in &used_positions {
        let label = format!("${pos}");
        match parsed_tokens.get(pos - 1) {
            None => {
                missing_positional.push(label.clone());
                issues.push(ValidationIssue {
                    code: "missing_positional_argument",
                    severity: ValidationSeverity::Error,
                    parameter: Some(label.clone()),
                    message: format!("required positional argument '{label}' is missing"),
                });
            }
            Some(token) if token.raw.trim().is_empty() => {
                issues.push(ValidationIssue {
                    code: "empty_positional_value",
                    severity: ValidationSeverity::Error,
                    parameter: Some(label.clone()),
                    message: format!("positional argument '{label}' cannot be empty"),
                });
            }
            Some(_) => {}
        }
    }

    // 7. Check unused extra arguments (named map keys, named tokens, and extra positional tokens).
    let mut unused_arguments: Vec<String> = Vec::new();
    let mut reported_unused_named: HashSet<String> = HashSet::new();

    for key in &sorted_named_keys {
        if template::is_valid_param_name(key)
            && !known_named.contains(key.as_str())
            && reported_unused_named.insert((*key).clone())
        {
            unused_arguments.push((*key).clone());
            issues.push(ValidationIssue {
                code: "unused_argument",
                severity: ValidationSeverity::Warning,
                parameter: Some((*key).clone()),
                message: format!("argument '{key}' is not referenced by this prompt"),
            });
        }
    }

    for (idx, token) in parsed_tokens.iter().enumerate() {
        let pos = idx + 1;
        match &token.named {
            Some((key, _)) => {
                if !known_named.contains(key.as_str())
                    && !uses_all_args
                    && !used_positions.contains(&pos)
                    && reported_unused_named.insert(key.clone())
                {
                    unused_arguments.push(key.clone());
                    issues.push(ValidationIssue {
                        code: "unused_argument",
                        severity: ValidationSeverity::Warning,
                        parameter: Some(key.clone()),
                        message: format!("argument '{key}' is not referenced by this prompt"),
                    });
                }
            }
            None => {
                if !uses_all_args && !used_positions.contains(&pos) {
                    let label = format!("${pos}");
                    unused_arguments.push(token.raw.clone());
                    issues.push(ValidationIssue {
                        code: "unused_positional_argument",
                        severity: ValidationSeverity::Warning,
                        parameter: Some(label),
                        message: format!(
                            "extra positional argument {:?} is not referenced by this prompt",
                            token.raw
                        ),
                    });
                }
            }
        }
    }

    // 8. Check parameter type constraints (explicit --type / MCP types override hint-inferred types).
    let mut effective_types: BTreeMap<String, ParamType> = BTreeMap::new();
    for ph in &placeholders {
        if let Some(hint) = ph.hint.as_deref() {
            if let Some(inferred) = extract_hint_type(hint) {
                effective_types.insert(ph.name.clone(), inferred);
            }
        }
    }
    for (key, ty) in explicit_types {
        effective_types.insert(key, ty);
    }

    for (param_name, constraint) in &effective_types {
        let effective_value = supplied_named
            .get(param_name)
            .map(String::as_str)
            .or_else(|| {
                placeholder_map
                    .get(param_name.as_str())
                    .and_then(|ph| ph.default.as_deref())
            });
        let Some(value) = effective_value else {
            continue;
        };
        if empty_required_params.contains(param_name) && *constraint == ParamType::NonEmpty {
            continue;
        }
        if !constraint.matches(value) {
            issues.push(ValidationIssue {
                code: "invalid_type",
                severity: ValidationSeverity::Error,
                parameter: Some(param_name.clone()),
                message: format!(
                    "parameter '{param_name}' value {value:?} does not satisfy type constraint '{constraint}'"
                ),
            });
        }
    }

    // 9. Perform dry-run expansion when includes resolved cleanly.
    let dry_run_rendered = if can_dry_run {
        store
            .expand_prompt(options.name, options.arguments, options.named)
            .ok()
            .map(|expansion| expansion.text)
    } else {
        None
    };

    let errors = issues
        .iter()
        .filter(|issue| issue.severity == ValidationSeverity::Error)
        .count();
    let warnings = issues
        .iter()
        .filter(|issue| issue.severity == ValidationSeverity::Warning)
        .count();
    let valid = errors == 0 && (!options.strict || warnings == 0);

    Ok(ValidationReport {
        name: options.name.to_string(),
        valid,
        strict: options.strict,
        errors,
        warnings,
        missing_required,
        missing_positional,
        unused_arguments,
        missing_includes: missing_includes_set.into_iter().collect(),
        issues,
        dry_run_rendered,
    })
}

/// Formats a deterministic human-readable validation report for terminal output.
pub fn format_human(report: &ValidationReport) -> String {
    let mut out = String::new();
    for issue in &report.issues {
        let level = match issue.severity {
            ValidationSeverity::Error => "error",
            ValidationSeverity::Warning => "warning",
        };
        match issue.parameter.as_deref() {
            Some(param) => out.push_str(&format!(
                "{level}[{}] {param}: {}\n",
                issue.code, issue.message
            )),
            None => out.push_str(&format!("{level}[{}]: {}\n", issue.code, issue.message)),
        }
    }

    let status = if report.valid { "VALID" } else { "INVALID" };
    out.push_str(&format!(
        "Validation ({status}) for '{}': {} error(s), {} warning(s).\n",
        report.name, report.errors, report.warnings
    ));
    out
}

#[allow(clippy::too_many_arguments)]
fn walk_includes(
    store: &PromptStore,
    current_name: &str,
    body: &str,
    depth: usize,
    stack: &mut Vec<String>,
    missing_includes: &mut BTreeSet<String>,
    seen_cycles: &mut HashSet<String>,
    seen_depth: &mut HashSet<String>,
    issues: &mut Vec<ValidationIssue>,
) {
    let mut rest = body;
    while let Some(pos) = rest.find(['\\', '{']) {
        rest = &rest[pos..];
        if rest.starts_with('\\') {
            if let Some((_, _, after)) = template::scan_escape_run(rest) {
                rest = after;
            } else {
                let slash_count = rest.bytes().take_while(|&b| b == b'\\').count();
                rest = &rest[slash_count..];
            }
            continue;
        }
        if let Some((inner, after)) = template::braces(rest) {
            if let Some(include_res) = template::parse_include(inner) {
                match include_res {
                    Ok(target) => {
                        if stack.iter().any(|existing| existing == target) {
                            let mut chain = stack.clone();
                            chain.push(target.to_string());
                            let chain_str = chain.join(" -> ");
                            if seen_cycles.insert(chain_str.clone()) {
                                issues.push(ValidationIssue {
                                    code: "include_cycle",
                                    severity: ValidationSeverity::Error,
                                    parameter: None,
                                    message: format!("include cycle detected: {chain_str}"),
                                });
                            }
                        } else if depth >= MAX_INCLUDE_DEPTH {
                            let mut chain = stack.clone();
                            chain.push(target.to_string());
                            let chain_str = chain.join(" -> ");
                            if seen_depth.insert(chain_str.clone()) {
                                issues.push(ValidationIssue {
                                    code: "include_depth_exceeded",
                                    severity: ValidationSeverity::Error,
                                    parameter: None,
                                    message: format!(
                                        "maximum include depth ({MAX_INCLUDE_DEPTH}) exceeded: {chain_str}"
                                    ),
                                });
                            }
                        } else if !store.exists(target).unwrap_or(false) {
                            if missing_includes.insert(target.to_string()) {
                                issues.push(ValidationIssue {
                                    code: "missing_include",
                                    severity: ValidationSeverity::Error,
                                    parameter: None,
                                    message: format!(
                                        "included prompt '{target}' (referenced by '{current_name}') does not exist"
                                    ),
                                });
                            }
                        } else if let Ok(child) = store.get_document(target) {
                            stack.push(target.to_string());
                            walk_includes(
                                store,
                                target,
                                &child.body,
                                depth + 1,
                                stack,
                                missing_includes,
                                seen_cycles,
                                seen_depth,
                                issues,
                            );
                            stack.pop();
                        }
                    }
                    Err(reason) => {
                        issues.push(ValidationIssue {
                            code: "invalid_include",
                            severity: ValidationSeverity::Error,
                            parameter: None,
                            message: format!(
                                "invalid include directive in '{current_name}': {reason}"
                            ),
                        });
                    }
                }
                rest = after;
                continue;
            }
        }
        rest = &rest[1..];
    }
}

/// Extracts an optional type constraint from a placeholder hint.
/// Recognizes exact type hints (`int`, `bool`, `url`, `enum(a,b)`) or explicit `type=<spec>`
/// prefixes (`type=int; max retries`). Free-form English hints return `None`.
fn extract_hint_type(hint: &str) -> Option<ParamType> {
    let trimmed = hint.trim();
    if let Ok(parsed) = ParamType::parse(trimmed) {
        return Some(parsed);
    }
    let after_prefix = strip_prefix_ignore_ascii_case(trimmed, "type=")?;
    let spec = extract_leading_type_spec(after_prefix);
    ParamType::parse(spec).ok()
}

fn extract_leading_type_spec(text: &str) -> &str {
    let mut paren_depth = 0usize;
    for (idx, ch) in text.char_indices() {
        match ch {
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            ';' | ',' | ' ' | '\t' if paren_depth == 0 => return &text[..idx],
            _ => {}
        }
    }
    text
}

fn strip_prefix_ignore_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    if text.len() < prefix.len() || !text.is_char_boundary(prefix.len()) {
        return None;
    }
    let head = &text[..prefix.len()];
    if head.eq_ignore_ascii_case(prefix) {
        Some(&text[prefix.len()..])
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static VALIDATE_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestStore(PromptStore);

    impl TestStore {
        fn new() -> Self {
            let seq = VALIDATE_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            Self(PromptStore::new(env::temp_dir().join(format!(
                "expander-mcp-validate-test-{}-{seq}",
                std::process::id()
            ))))
        }
    }

    impl Drop for TestStore {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0.root());
        }
    }

    #[test]
    fn validates_required_positional_unused_and_dry_run_render() {
        let test = TestStore::new();
        let store = &test.0;

        store
            .set(
                "review",
                "Inspect {{FILE: target path}} for {{FOCUS=security}} with $1. {{NOTES?}}",
            )
            .unwrap();

        // Missing required FILE and $1.
        let missing = validate_prompt(
            store,
            &ValidateOptions {
                name: "review",
                arguments: "",
                named: &HashMap::new(),
                types: &BTreeMap::new(),
                strict: false,
            },
        )
        .unwrap();
        assert!(!missing.valid);
        assert_eq!(missing.missing_required, vec!["FILE"]);
        assert_eq!(missing.missing_positional, vec!["$1"]);
        assert_eq!(missing.errors, 2);

        // Passing required values plus an unused extra argument: valid in non-strict, invalid in strict.
        let extra = validate_prompt(
            store,
            &ValidateOptions {
                name: "review",
                arguments: "crate-core FILE=src/lib.rs EXTRA=unused",
                named: &HashMap::new(),
                types: &BTreeMap::new(),
                strict: false,
            },
        )
        .unwrap();
        assert!(extra.valid);
        assert_eq!(extra.errors, 0);
        assert_eq!(extra.warnings, 1);
        assert_eq!(extra.unused_arguments, vec!["EXTRA"]);
        assert_eq!(
            extra.dry_run_rendered.as_deref(),
            Some("Inspect src/lib.rs for security with crate-core. {{NOTES?}}")
        );

        let extra_strict = validate_prompt(
            store,
            &ValidateOptions {
                name: "review",
                arguments: "crate-core FILE=src/lib.rs EXTRA=unused",
                named: &HashMap::new(),
                types: &BTreeMap::new(),
                strict: true,
            },
        )
        .unwrap();
        assert!(!extra_strict.valid);
        assert_eq!(extra_strict.warnings, 1);
    }

    #[test]
    fn validates_type_and_empty_constraints_from_hints_and_explicit_flags() {
        let test = TestStore::new();
        let store = &test.0;

        store
            .set(
                "deploy",
                "Deploy {{SERVICE}} count={{RETRIES: type=positive_int; retry count}} dry={{DRY_RUN=false: bool}} env={{ENV=staging: enum(dev,staging,prod)}} url={{ENDPOINT: url}} meta={{META: json}}",
            )
            .unwrap();

        // Valid values across every type.
        let ok = validate_prompt(
            store,
            &ValidateOptions {
                name: "deploy",
                arguments: r#"SERVICE=api RETRIES=3 DRY_RUN=true ENV=prod ENDPOINT=https://api.example.com META={"ok":true}"#,
                named: &HashMap::new(),
                types: &BTreeMap::new(),
                strict: true,
            },
        )
        .unwrap();
        assert!(ok.valid, "unexpected issues: {:?}", ok.issues);
        assert_eq!(ok.errors, 0);
        assert_eq!(ok.warnings, 0);

        // Invalid types and empty required parameter.
        let bad = validate_prompt(
            store,
            &ValidateOptions {
                name: "deploy",
                arguments: r#"SERVICE="" RETRIES=0 DRY_RUN=maybe ENV=qa ENDPOINT=ftp://bad META={oops"#,
                named: &HashMap::new(),
                types: &BTreeMap::new(),
                strict: false,
            },
        )
        .unwrap();
        assert!(!bad.valid);
        assert!(
            bad.issues
                .iter()
                .any(|i| i.code == "empty_required_value"
                    && i.parameter.as_deref() == Some("SERVICE"))
        );
        let invalid_type_params: BTreeSet<&str> = bad
            .issues
            .iter()
            .filter(|i| i.code == "invalid_type")
            .filter_map(|i| i.parameter.as_deref())
            .collect();
        assert_eq!(
            invalid_type_params,
            BTreeSet::from(["RETRIES", "DRY_RUN", "ENV", "ENDPOINT", "META"])
        );

        // Explicit --type override on a parameter without a type hint.
        let types = BTreeMap::from([("SERVICE".to_string(), "enum(api,web)".to_string())]);
        let explicit_bad = validate_prompt(
            store,
            &ValidateOptions {
                name: "deploy",
                arguments: r#"SERVICE=worker RETRIES=2 ENDPOINT=https://a.test META=1"#,
                named: &HashMap::new(),
                types: &types,
                strict: false,
            },
        )
        .unwrap();
        assert!(!explicit_bad.valid);
        assert!(
            explicit_bad
                .issues
                .iter()
                .any(|i| i.code == "invalid_type" && i.parameter.as_deref() == Some("SERVICE"))
        );
    }

    #[test]
    fn validates_missing_includes_and_cycles_without_mutating_store() {
        let test = TestStore::new();
        let store = &test.0;

        store
            .set("parent", "Start {{> child}} {{> missing-one}}")
            .unwrap();
        store.set("child", "Child {{> missing-two}}").unwrap();

        let report = validate_prompt(
            store,
            &ValidateOptions {
                name: "parent",
                arguments: "",
                named: &HashMap::new(),
                types: &BTreeMap::new(),
                strict: false,
            },
        )
        .unwrap();
        assert!(!report.valid);
        assert_eq!(report.missing_includes, vec!["missing-one", "missing-two"]);
        assert!(report.dry_run_rendered.is_none());

        store.set("loop-a", "A {{> loop-b}}").unwrap();
        store.set("loop-b", "B {{> loop-a}}").unwrap();
        let cyc = validate_prompt(
            store,
            &ValidateOptions {
                name: "loop-a",
                arguments: "",
                named: &HashMap::new(),
                types: &BTreeMap::new(),
                strict: false,
            },
        )
        .unwrap();
        assert!(!cyc.valid);
        assert!(cyc.issues.iter().any(|i| i.code == "include_cycle"));

        let human = format_human(&cyc);
        assert!(human.contains("Validation (INVALID) for 'loop-a'"));
        assert!(!human.contains('\u{2014}'));
    }

    #[test]
    fn recognizes_bare_lowercase_parameters_and_rejects_bad_type_specs() {
        let test = TestStore::new();
        let store = &test.0;

        store.set("lower", "Check {{target}} now.").unwrap();
        let ok = validate_prompt(
            store,
            &ValidateOptions {
                name: "lower",
                arguments: "target=auth",
                named: &HashMap::new(),
                types: &BTreeMap::new(),
                strict: true,
            },
        )
        .unwrap();
        assert!(ok.valid);
        assert!(ok.unused_arguments.is_empty());

        assert!(parse_type_flag("NO_EQUALS").is_err());
        assert!(parse_type_flag("123=int").is_err());
        assert!(parse_type_flag("COUNT=bogus_type").is_err());
        assert!(parse_type_flag("ENV=enum()").is_err());
        assert_eq!(
            parse_type_flag("COUNT=int").unwrap(),
            ("COUNT".to_string(), "int".to_string())
        );
    }
}

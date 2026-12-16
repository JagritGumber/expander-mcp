use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fmt;

/// Longest `{{...}}` the scanner looks across, which keeps scanning linear in the prompt size.
const MAX_BRACES: usize = 256;

/// Maximum byte length of a named template parameter identifier.
pub const MAX_PARAM_NAME_LEN: usize = 64;

/// Maximum nested include depth for `{{> prompt_name}}` composition.
pub const MAX_INCLUDE_DEPTH: usize = 8;

/// Maximum expanded size in bytes produced by recursive include resolution (1 MiB).
pub const MAX_INCLUDED_BYTES: usize = 1_048_576;

/// Errors returned while resolving `{{> prompt_name}}` include directives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncludeError {
    InvalidName {
        name: String,
        reason: String,
    },
    Cycle {
        chain: Vec<String>,
    },
    MaxDepthExceeded {
        name: String,
        max_depth: usize,
        chain: Vec<String>,
    },
    SizeLimitExceeded {
        max_bytes: usize,
    },
    LoadFailed {
        name: String,
        message: String,
    },
}

impl fmt::Display for IncludeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName { name, reason } => {
                write!(f, "invalid include target '{name}': {reason}")
            }
            Self::Cycle { chain } => {
                write!(f, "include cycle detected: {}", chain.join(" -> "))
            }
            Self::MaxDepthExceeded {
                name,
                max_depth,
                chain,
            } => {
                write!(
                    f,
                    "maximum include depth ({max_depth}) exceeded while including '{name}' ({})",
                    chain.join(" -> ")
                )
            }
            Self::SizeLimitExceeded { max_bytes } => {
                write!(
                    f,
                    "expanded include size exceeded limit of {max_bytes} bytes"
                )
            }
            Self::LoadFailed { name, message } => {
                write!(f, "could not include prompt '{name}': {message}")
            }
        }
    }
}

impl std::error::Error for IncludeError {}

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

/// One include expansion edge recorded during deterministic render tracing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IncludeTraceStep {
    pub from: String,
    pub target: String,
    pub depth: usize,
    pub bytes: usize,
}

/// How a resolved named variable received its value during prompt rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VarSource {
    Named,
    ArgumentToken,
    Default,
}

/// A named variable or blank resolved during prompt rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedVar {
    pub name: String,
    pub value: String,
    pub source: VarSource,
    pub occurrences: usize,
}

/// A default value applied during prompt rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DefaultUsed {
    pub name: String,
    pub value: String,
    pub occurrences: usize,
}

/// A positional argument token (`$1`..`$9`, `$ARGUMENTS`, `{{args}}`) resolved during rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedPositional {
    pub token: String,
    pub value: String,
    pub occurrences: usize,
}

/// Output size and include depth statistics for a rendered prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RenderStats {
    pub bytes: usize,
    pub chars: usize,
    pub lines: usize,
    pub include_count: usize,
    pub max_include_depth: usize,
}

/// Full deterministic trace of a prompt render including include chain, resolved
/// variables, defaults used, unresolved blanks, and output statistics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RenderTrace {
    pub name: String,
    pub rendered: String,
    pub include_chain: Vec<IncludeTraceStep>,
    pub resolved_named: Vec<ResolvedVar>,
    pub resolved_positional: Vec<ResolvedPositional>,
    pub defaults_used: Vec<DefaultUsed>,
    pub unresolved: Vec<Placeholder>,
    pub stats: RenderStats,
}

#[cfg(test)]
pub fn expand(prompt: &str, arguments: &str) -> Expansion {
    expand_with(prompt, arguments, &HashMap::new())
}

/// Expands `prompt` in a single pass, so substituted values are never expanded again.
/// `named` values (from MCP `prompts/get`) take precedence over `NAME=value` tokens.
#[cfg(test)]
pub fn expand_with(prompt: &str, arguments: &str, named: &HashMap<String, String>) -> Expansion {
    expand_segments(
        &[ResolvedSegment::Template(prompt.to_string())],
        arguments,
        named,
        None,
    )
}

/// Resolves `{{> prompt_name}}` include directives recursively with cycle detection,
/// bounded recursion depth, and bounded total output size.
pub fn resolve_includes<F>(
    root_name: Option<&str>,
    prompt: &str,
    max_depth: usize,
    mut loader: F,
) -> Result<String, IncludeError>
where
    F: FnMut(&str) -> Result<String, String>,
{
    let segments = resolve_include_segments(root_name, prompt, max_depth, &mut loader, None)?;
    let total_len: usize = segments.iter().map(ResolvedSegment::len).sum();
    let mut out = String::with_capacity(total_len);
    for segment in segments {
        match segment {
            ResolvedSegment::Literal(text) | ResolvedSegment::Template(text) => out.push_str(&text),
        }
    }
    Ok(out)
}

/// Resolves `{{> prompt_name}}` include directives and expands all placeholders in a single pass,
/// so argument values containing `{{> ...}}` are never expanded as includes.
pub fn expand_with_includes<F>(
    root_name: Option<&str>,
    prompt: &str,
    arguments: &str,
    named: &HashMap<String, String>,
    max_depth: usize,
    mut loader: F,
) -> Result<Expansion, IncludeError>
where
    F: FnMut(&str) -> Result<String, String>,
{
    let segments = resolve_include_segments(root_name, prompt, max_depth, &mut loader, None)?;
    Ok(expand_segments(&segments, arguments, named, None))
}

/// Like [`expand_with_includes`], but additionally captures a deterministic [`RenderTrace`]
/// detailing the expanded include chain, resolved named and positional variables, defaults used,
/// unresolved blanks, and rendered output statistics.
pub fn expand_with_includes_traced<F>(
    root_name: &str,
    prompt: &str,
    arguments: &str,
    named: &HashMap<String, String>,
    max_depth: usize,
    mut loader: F,
) -> Result<RenderTrace, IncludeError>
where
    F: FnMut(&str) -> Result<String, String>,
{
    let mut include_chain = Vec::new();
    let segments = resolve_include_segments(
        Some(root_name),
        prompt,
        max_depth,
        &mut loader,
        Some(&mut include_chain),
    )?;
    let mut recorder = TraceRecorder::default();
    let expansion = expand_segments(&segments, arguments, named, Some(&mut recorder));
    let stats = compute_render_stats(&expansion.text, &include_chain);

    Ok(RenderTrace {
        name: root_name.to_string(),
        rendered: expansion.text,
        include_chain,
        resolved_named: recorder.resolved_named,
        resolved_positional: recorder.resolved_positional,
        defaults_used: recorder.defaults_used,
        unresolved: expansion.unresolved,
        stats,
    })
}

pub fn compute_render_stats(text: &str, include_chain: &[IncludeTraceStep]) -> RenderStats {
    RenderStats {
        bytes: text.len(),
        chars: text.chars().count(),
        lines: text.lines().count(),
        include_count: include_chain.len(),
        max_include_depth: include_chain
            .iter()
            .map(|step| step.depth)
            .max()
            .unwrap_or(0),
    }
}

/// Formats a human-readable render trace report for terminal output.
pub fn format_render_trace_human(trace: &RenderTrace) -> String {
    let mut out = String::new();
    out.push_str(&format!("Render trace: {}\n", trace.name));
    out.push_str(&format!(
        "Stats: {} line(s), {} char(s), {} byte(s), {} include(s) (max depth {})\n",
        trace.stats.lines,
        trace.stats.chars,
        trace.stats.bytes,
        trace.stats.include_count,
        trace.stats.max_include_depth
    ));

    if trace.include_chain.is_empty() {
        out.push_str("Include chain: (none)\n");
    } else {
        out.push_str(&format!("Include chain ({}):\n", trace.include_chain.len()));
        for step in &trace.include_chain {
            out.push_str(&format!(
                "  [depth {}] {} -> {} ({}B)\n",
                step.depth, step.from, step.target, step.bytes
            ));
        }
    }

    if trace.resolved_named.is_empty() {
        out.push_str("Resolved named vars: (none)\n");
    } else {
        out.push_str(&format!(
            "Resolved named vars ({}):\n",
            trace.resolved_named.len()
        ));
        for var in &trace.resolved_named {
            let source = match var.source {
                VarSource::Named => "named",
                VarSource::ArgumentToken => "argument_token",
                VarSource::Default => "default",
            };
            out.push_str(&format!(
                "  {} = {:?} ({source}, {}x)\n",
                var.name, var.value, var.occurrences
            ));
        }
    }

    if trace.resolved_positional.is_empty() {
        out.push_str("Resolved positional vars: (none)\n");
    } else {
        out.push_str(&format!(
            "Resolved positional vars ({}):\n",
            trace.resolved_positional.len()
        ));
        for pos in &trace.resolved_positional {
            out.push_str(&format!(
                "  {} = {:?} ({}x)\n",
                pos.token, pos.value, pos.occurrences
            ));
        }
    }

    if trace.defaults_used.is_empty() {
        out.push_str("Defaults used: (none)\n");
    } else {
        out.push_str(&format!("Defaults used ({}):\n", trace.defaults_used.len()));
        for def in &trace.defaults_used {
            out.push_str(&format!(
                "  {} = {:?} ({}x)\n",
                def.name, def.value, def.occurrences
            ));
        }
    }

    if !trace.unresolved.is_empty() {
        let names: Vec<String> = trace
            .unresolved
            .iter()
            .map(|blank| {
                let kind = if blank.required {
                    "required"
                } else {
                    "optional"
                };
                format!("{} ({kind})", blank.name)
            })
            .collect();
        out.push_str(&format!("Unresolved blanks: {}\n", names.join(", ")));
    }

    out.push_str("\n--- Rendered Output ---\n");
    out.push_str(&trace.rendered);
    if !trace.rendered.ends_with('\n') {
        out.push('\n');
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedSegment {
    Literal(String),
    Template(String),
}

impl ResolvedSegment {
    fn len(&self) -> usize {
        match self {
            Self::Literal(text) | Self::Template(text) => text.len(),
        }
    }
}

#[derive(Default)]
struct TraceRecorder {
    resolved_named: Vec<ResolvedVar>,
    named_index: HashMap<String, usize>,
    defaults_used: Vec<DefaultUsed>,
    default_index: HashMap<String, usize>,
    resolved_positional: Vec<ResolvedPositional>,
    positional_index: HashMap<String, usize>,
}

impl TraceRecorder {
    fn record_named(&mut self, name: &str, value: &str, source: VarSource) {
        if let Some(&idx) = self.named_index.get(name) {
            self.resolved_named[idx].occurrences += 1;
        } else {
            self.named_index
                .insert(name.to_string(), self.resolved_named.len());
            self.resolved_named.push(ResolvedVar {
                name: name.to_string(),
                value: value.to_string(),
                source,
                occurrences: 1,
            });
        }
        if source == VarSource::Default {
            if let Some(&idx) = self.default_index.get(name) {
                self.defaults_used[idx].occurrences += 1;
            } else {
                self.default_index
                    .insert(name.to_string(), self.defaults_used.len());
                self.defaults_used.push(DefaultUsed {
                    name: name.to_string(),
                    value: value.to_string(),
                    occurrences: 1,
                });
            }
        }
    }

    fn record_positional(&mut self, token: &str, value: &str) {
        if let Some(&idx) = self.positional_index.get(token) {
            self.resolved_positional[idx].occurrences += 1;
        } else {
            self.positional_index
                .insert(token.to_string(), self.resolved_positional.len());
            self.resolved_positional.push(ResolvedPositional {
                token: token.to_string(),
                value: value.to_string(),
                occurrences: 1,
            });
        }
    }
}

fn expand_segments(
    segments: &[ResolvedSegment],
    arguments: &str,
    named: &HashMap<String, String>,
    mut trace: Option<&mut TraceRecorder>,
) -> Expansion {
    let parsed_tokens = tokenize_arguments(arguments);
    let mut values: HashMap<&str, (&str, VarSource)> = parsed_tokens
        .iter()
        .filter_map(|token| {
            token
                .named
                .as_ref()
                .map(|(k, v)| (k.as_str(), (v.as_str(), VarSource::ArgumentToken)))
        })
        .collect();
    for (key, value) in named {
        values.insert(key.as_str(), (value.as_str(), VarSource::Named));
    }
    let blanks = Blanks::scan_segments(segments);

    let capacity: usize = segments.iter().map(ResolvedSegment::len).sum();
    let mut text = String::with_capacity(capacity);
    let mut unresolved = Vec::new();
    let mut reported: HashSet<String> = HashSet::new();

    for segment in segments {
        match segment {
            ResolvedSegment::Literal(literal) => text.push_str(literal),
            ResolvedSegment::Template(prompt) => {
                expand_template_slice(
                    prompt,
                    arguments,
                    &parsed_tokens,
                    &values,
                    &blanks,
                    &mut text,
                    &mut unresolved,
                    &mut reported,
                    trace.as_deref_mut(),
                );
            }
        }
    }

    Expansion { text, unresolved }
}

#[allow(clippy::too_many_arguments)]
fn expand_template_slice(
    prompt: &str,
    arguments: &str,
    parsed_tokens: &[ParsedToken],
    values: &HashMap<&str, (&str, VarSource)>,
    blanks: &Blanks,
    text: &mut String,
    unresolved: &mut Vec<Placeholder>,
    reported: &mut HashSet<String>,
    mut trace: Option<&mut TraceRecorder>,
) {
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
            if let Some(rec) = trace.as_deref_mut() {
                rec.record_positional("$ARGUMENTS", arguments);
            }
            rest = after;
        } else if let Some(position) = positional_index(rest) {
            let value = parsed_tokens
                .get(position - 1)
                .map(|token| token.raw.as_str())
                .unwrap_or_default();
            text.push_str(value);
            if let Some(rec) = trace.as_deref_mut() {
                rec.record_positional(&format!("${position}"), value);
            }
            rest = &rest[2..];
        } else if let Some((inner, after)) = braces(rest) {
            let whole = &rest[..rest.len() - after.len()];
            if inner == "args" {
                text.push_str(arguments);
                if let Some(rec) = trace.as_deref_mut() {
                    rec.record_positional("{{args}}", arguments);
                }
            } else if let Some(blank) = parse(inner)
                .and_then(|parsed| blanks.get(&parsed.name))
                .or_else(|| blanks.get(inner))
            {
                if let Some(&(value, source)) = values.get(blank.name.as_str()) {
                    text.push_str(value);
                    if let Some(rec) = trace.as_deref_mut() {
                        rec.record_named(&blank.name, value, source);
                    }
                } else if let Some(default_value) = blank.default.as_deref() {
                    text.push_str(default_value);
                    if let Some(rec) = trace.as_deref_mut() {
                        rec.record_named(&blank.name, default_value, VarSource::Default);
                    }
                } else {
                    text.push_str(whole);
                    if reported.insert(blank.name.clone()) {
                        unresolved.push(blank.clone());
                    }
                }
            } else if let Some(&(value, source)) =
                values.get(inner).filter(|_| is_valid_param_name(inner))
            {
                text.push_str(value);
                if let Some(rec) = trace.as_deref_mut() {
                    rec.record_named(inner, value, source);
                }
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
}

fn resolve_include_segments<F>(
    root_name: Option<&str>,
    prompt: &str,
    max_depth: usize,
    loader: &mut F,
    include_chain: Option<&mut Vec<IncludeTraceStep>>,
) -> Result<Vec<ResolvedSegment>, IncludeError>
where
    F: FnMut(&str) -> Result<String, String>,
{
    let mut stack = Vec::new();
    if let Some(name) = root_name {
        stack.push(name.to_string());
    }
    let mut segments = Vec::new();
    let mut total_bytes = 0usize;
    resolve_include_recursive(
        prompt,
        0,
        max_depth,
        &mut stack,
        &mut segments,
        &mut total_bytes,
        loader,
        include_chain,
    )?;
    Ok(segments)
}

fn push_segment(
    segments: &mut Vec<ResolvedSegment>,
    total_bytes: &mut usize,
    is_literal: bool,
    chunk: &str,
) -> Result<(), IncludeError> {
    if chunk.is_empty() {
        return Ok(());
    }
    let next = total_bytes.saturating_add(chunk.len());
    if next > MAX_INCLUDED_BYTES {
        return Err(IncludeError::SizeLimitExceeded {
            max_bytes: MAX_INCLUDED_BYTES,
        });
    }
    *total_bytes = next;
    match (is_literal, segments.last_mut()) {
        (true, Some(ResolvedSegment::Literal(existing))) => existing.push_str(chunk),
        (false, Some(ResolvedSegment::Template(existing))) => existing.push_str(chunk),
        (true, _) => segments.push(ResolvedSegment::Literal(chunk.to_string())),
        (false, _) => segments.push(ResolvedSegment::Template(chunk.to_string())),
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn resolve_include_recursive<F>(
    prompt: &str,
    depth: usize,
    max_depth: usize,
    stack: &mut Vec<String>,
    segments: &mut Vec<ResolvedSegment>,
    total_bytes: &mut usize,
    loader: &mut F,
    mut include_chain: Option<&mut Vec<IncludeTraceStep>>,
) -> Result<(), IncludeError>
where
    F: FnMut(&str) -> Result<String, String>,
{
    let mut rest = prompt;
    while let Some(index) = rest.find(['\\', '{']) {
        push_segment(segments, total_bytes, false, &rest[..index])?;
        rest = &rest[index..];

        if rest.starts_with('\\') {
            let slash_count = rest.bytes().take_while(|&b| b == b'\\').count();
            let after_slashes = &rest[slash_count..];
            if let Some((inner, after)) = braces(after_slashes) {
                if let Some(include_res) = parse_include(inner) {
                    if slash_count % 2 == 1 {
                        // Odd backslash run escapes `{{`; keep verbatim so expand_with unescapes it.
                        push_segment(segments, total_bytes, false, &rest[..slash_count + 2])?;
                        rest = &after_slashes[2..];
                        continue;
                    }
                    // Even backslash run emits literal backslashes and resolves the include.
                    let literal_slashes = "\\".repeat(slash_count / 2);
                    push_segment(segments, total_bytes, true, &literal_slashes)?;
                    resolve_single_include(
                        inner,
                        include_res,
                        depth,
                        max_depth,
                        stack,
                        segments,
                        total_bytes,
                        loader,
                        include_chain.as_deref_mut(),
                    )?;
                    rest = after;
                    continue;
                }
            }
            // Non-include escape sequence: preserve verbatim for expand_with.
            if after_slashes.starts_with("{{") && slash_count % 2 == 1 {
                push_segment(segments, total_bytes, false, &rest[..slash_count + 2])?;
                rest = &after_slashes[2..];
            } else {
                push_segment(segments, total_bytes, false, &rest[..slash_count])?;
                rest = after_slashes;
            }
            continue;
        }

        if let Some((inner, after)) = braces(rest) {
            if let Some(include_res) = parse_include(inner) {
                resolve_single_include(
                    inner,
                    include_res,
                    depth,
                    max_depth,
                    stack,
                    segments,
                    total_bytes,
                    loader,
                    include_chain.as_deref_mut(),
                )?;
                rest = after;
                continue;
            }
        }

        push_segment(segments, total_bytes, false, &rest[..1])?;
        rest = &rest[1..];
    }

    push_segment(segments, total_bytes, false, rest)
}

#[allow(clippy::too_many_arguments)]
fn resolve_single_include<F>(
    inner: &str,
    include_res: Result<&str, String>,
    depth: usize,
    max_depth: usize,
    stack: &mut Vec<String>,
    segments: &mut Vec<ResolvedSegment>,
    total_bytes: &mut usize,
    loader: &mut F,
    mut include_chain: Option<&mut Vec<IncludeTraceStep>>,
) -> Result<(), IncludeError>
where
    F: FnMut(&str) -> Result<String, String>,
{
    let target = match include_res {
        Ok(name) => name,
        Err(reason) => {
            let raw_name = inner.strip_prefix('>').unwrap_or(inner).trim().to_string();
            return Err(IncludeError::InvalidName {
                name: raw_name,
                reason,
            });
        }
    };

    if stack.iter().any(|existing| existing == target) {
        let mut chain = stack.clone();
        chain.push(target.to_string());
        return Err(IncludeError::Cycle { chain });
    }
    if depth >= max_depth {
        let mut chain = stack.clone();
        chain.push(target.to_string());
        return Err(IncludeError::MaxDepthExceeded {
            name: target.to_string(),
            max_depth,
            chain,
        });
    }

    let child = loader(target).map_err(|message| IncludeError::LoadFailed {
        name: target.to_string(),
        message,
    })?;
    if let Some(chain) = include_chain.as_deref_mut() {
        let from = stack
            .last()
            .cloned()
            .unwrap_or_else(|| "<root>".to_string());
        chain.push(IncludeTraceStep {
            from,
            target: target.to_string(),
            depth: depth + 1,
            bytes: child.len(),
        });
    }
    stack.push(target.to_string());
    let result = resolve_include_recursive(
        &child,
        depth + 1,
        max_depth,
        stack,
        segments,
        total_bytes,
        loader,
        include_chain,
    );
    stack.pop();
    result
}

/// Parses an include directive body (the text inside `{{...}}`).
/// Returns `None` if `inner` is not an include directive, `Some(Ok(name))` for a valid
/// `{{> prompt_name}}` directive, and `Some(Err(reason))` for an invalid target name.
pub fn parse_include(inner: &str) -> Option<Result<&str, String>> {
    let raw = inner.strip_prefix('>')?;
    let target = raw.trim();
    if target.is_empty() {
        return Some(Err("include directive requires a prompt name".into()));
    }
    match crate::store::validate_name(target) {
        Ok(()) => Some(Ok(target)),
        Err(reason) => Some(Err(reason)),
    }
}

/// Direct `{{> prompt_name}}` include targets referenced by `prompt`, in first-appearance order.
/// Escaped directives such as `\{{> name}}` are ignored.
pub fn includes(prompt: &str) -> Vec<String> {
    let mut found = Vec::new();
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
        if let Some((inner, after)) = braces(rest) {
            if let Some(Ok(target)) = parse_include(inner) {
                if !found.iter().any(|existing: &String| existing == target) {
                    found.push(target.to_string());
                }
                rest = after;
                continue;
            }
        }
        rest = &rest[1..];
    }
    found
}

/// Every named blank in `prompt`, in first-appearance order. See [`Placeholder`].
pub fn placeholders(prompt: &str) -> Vec<Placeholder> {
    Blanks::scan(prompt).list
}

/// Bare lowercase/mixed `{{name}}` parameters that `expand_with` substitutes when `name=value`
/// is supplied, in first-appearance order (excluding formal [`placeholders`] and `{{args}}`).
pub(crate) fn bare_named_parameters(prompt: &str) -> Vec<String> {
    let mut found = Vec::new();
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
                if inner != "args"
                    && parse_include(inner).is_none()
                    && parse(inner).is_none()
                    && is_valid_param_name(inner)
                {
                    if !found.iter().any(|existing: &String| existing == inner) {
                        found.push(inner.to_string());
                    }
                    rest = after;
                } else if parse(inner).is_some()
                    || parse_include(inner).is_some()
                    || inner == "args"
                {
                    rest = after;
                } else {
                    rest = &rest[2..];
                }
            }
            None => rest = &rest[1..],
        }
    }
    found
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
        } else if let Some((inner, after)) = braces(rest).filter(|(inner, _)| {
            *inner == "args" || parse(inner).is_some() || parse_include(inner).is_some()
        }) {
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
                if let Some(include_res) = parse_include(inner) {
                    if let Err(reason) = include_res {
                        issues.push(TemplateIssue {
                            token: token.to_string(),
                            message: format!("invalid include directive: {reason}"),
                        });
                    }
                    rest = after;
                } else if let Some(blank) = parse(inner) {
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
        blanks.scan_slice(prompt);
        blanks
    }

    fn scan_segments(segments: &[ResolvedSegment]) -> Self {
        let mut blanks = Self {
            list: Vec::new(),
            index: HashMap::new(),
        };
        for segment in segments {
            if let ResolvedSegment::Template(prompt) = segment {
                blanks.scan_slice(prompt);
            }
        }
        blanks
    }

    fn scan_slice(&mut self, prompt: &str) {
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
                        self.merge(blank);
                        rest = after;
                    }
                    None => rest = &rest[2..],
                },
                None => rest = &rest[1..],
            }
        }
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
pub(crate) fn scan_escape_run(rest: &str) -> Option<(usize, &str, &str)> {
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

pub(crate) fn is_reserved_args_modifier(inner: &str) -> bool {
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

pub(crate) struct ParsedToken {
    pub(crate) raw: String,
    pub(crate) named: Option<(String, String)>,
}

/// Splits an invocation argument string into positional tokens and `KEY=value` pairs.
/// Supports quoted positional values (`"two words"`) and quoted named values
/// (`KEY="value with spaces"` or `KEY='value with spaces'`). Apostrophes inside unquoted
/// words (such as `don't`) and unclosed quotes are kept literally.
pub(crate) fn tokenize_arguments(input: &str) -> Vec<ParsedToken> {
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
pub(crate) fn braces(text: &str) -> Option<(&str, &str)> {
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

pub(crate) fn parse(inner: &str) -> Option<Placeholder> {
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
pub(crate) fn is_blank_name(name: &str) -> bool {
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

    #[test]
    fn includes_extracts_unique_direct_targets_and_respects_escaping() {
        let prompt = r"Header: {{> header}} then {{>body}} again {{> header }} escaped \{{> ignored}} double \\{{> active}} invalid {{> ../bad}}.";
        assert_eq!(includes(prompt), vec!["header", "body", "active"]);

        let issues = validate_template("Valid {{> ok}} invalid {{> }} and {{> ../escape}}.");
        assert_eq!(issues.len(), 2);
        assert!(issues[0].message.contains("invalid include directive"));
        assert!(issues[1].message.contains("invalid include directive"));
    }

    #[test]
    fn resolves_nested_diamond_and_repeated_includes_with_shared_variables() {
        let library = HashMap::from([
            ("common", "Rule: check {{FOCUS=security}}."),
            ("left", "[L {{> common}} {{FILE}}]"),
            ("right", "[R {{> common}} {{FOCUS}}]"),
            ("root", "{{> left}} + {{> right}} + {{> common}} ($1)"),
        ]);

        let loader = |name: &str| {
            library
                .get(name)
                .map(|text| (*text).to_string())
                .ok_or_else(|| format!("prompt '{name}' was not found"))
        };

        let resolved =
            resolve_includes(Some("root"), library["root"], MAX_INCLUDE_DEPTH, loader).unwrap();
        assert_eq!(
            resolved,
            "[L Rule: check {{FOCUS=security}}. {{FILE}}] + [R Rule: check {{FOCUS=security}}. {{FOCUS}}] + Rule: check {{FOCUS=security}}. ($1)"
        );

        let expanded = expand_with_includes(
            Some("root"),
            library["root"],
            "alpha FILE=src/lib.rs",
            &HashMap::new(),
            MAX_INCLUDE_DEPTH,
            loader,
        )
        .unwrap();
        assert_eq!(
            expanded.text,
            "[L Rule: check security. src/lib.rs] + [R Rule: check security. security] + Rule: check security. (alpha)"
        );
        assert!(expanded.unresolved.is_empty());

        // Single-pass safety: argument values containing `{{> ...}}` must never expand as includes.
        let injected = expand_with_includes(
            Some("root"),
            "File: {{FILE}} Alt: {{ALT}}",
            r#"FILE="{{> common}}" ALT={{>common}}"#,
            &HashMap::new(),
            MAX_INCLUDE_DEPTH,
            loader,
        )
        .unwrap();
        assert_eq!(injected.text, "File: {{> common}} Alt: {{>common}}");
    }

    #[test]
    fn include_escaping_handles_odd_and_even_backslash_runs() {
        let library = HashMap::from([("plain", "hello"), ("var", "{{TARGET=world}}")]);
        let loader = |name: &str| {
            library
                .get(name)
                .map(|text| (*text).to_string())
                .ok_or_else(|| format!("prompt '{name}' was not found"))
        };

        let prompt = r"\{{> plain}} \\{{> plain}} \\\{{> plain}} \\{{> var}}";
        let expanded = expand_with_includes(
            Some("root"),
            prompt,
            "",
            &HashMap::new(),
            MAX_INCLUDE_DEPTH,
            loader,
        )
        .unwrap();
        assert_eq!(expanded.text, r"{{> plain}} \hello \{{> plain}} \world");
    }

    #[test]
    fn detects_self_and_multi_hop_include_cycles_deterministically() {
        let library = HashMap::from([
            ("self_loop", "Start {{> self_loop}}"),
            ("a", "A -> {{> b}}"),
            ("b", "B -> {{> c}}"),
            ("c", "C -> {{> a}}"),
        ]);
        let loader = |name: &str| {
            library
                .get(name)
                .map(|text| (*text).to_string())
                .ok_or_else(|| format!("prompt '{name}' was not found"))
        };

        let self_err = resolve_includes(
            Some("self_loop"),
            library["self_loop"],
            MAX_INCLUDE_DEPTH,
            loader,
        )
        .unwrap_err();
        assert_eq!(
            self_err,
            IncludeError::Cycle {
                chain: vec!["self_loop".into(), "self_loop".into()]
            }
        );
        assert_eq!(
            self_err.to_string(),
            "include cycle detected: self_loop -> self_loop"
        );

        let cycle_err =
            resolve_includes(Some("a"), library["a"], MAX_INCLUDE_DEPTH, loader).unwrap_err();
        assert_eq!(
            cycle_err,
            IncludeError::Cycle {
                chain: vec!["a".into(), "b".into(), "c".into(), "a".into()]
            }
        );
        assert_eq!(
            cycle_err.to_string(),
            "include cycle detected: a -> b -> c -> a"
        );
    }

    #[test]
    fn enforces_bounded_include_recursion_depth_and_size_limit() {
        let mut chain = HashMap::new();
        for idx in 0..=MAX_INCLUDE_DEPTH + 1 {
            let body = if idx <= MAX_INCLUDE_DEPTH {
                format!("L{idx}({{{{> n{}}}}})", idx + 1)
            } else {
                "LEAF".to_string()
            };
            chain.insert(format!("n{idx}"), body);
        }

        let loader = |name: &str| {
            chain
                .get(name)
                .cloned()
                .ok_or_else(|| format!("prompt '{name}' was not found"))
        };

        // Starting from n1 hits depth == MAX_INCLUDE_DEPTH (n1 -> ... -> n9) and succeeds.
        let ok = resolve_includes(Some("n1"), &chain["n1"], MAX_INCLUDE_DEPTH, loader).unwrap();
        assert!(ok.contains("LEAF"));

        // Starting from n0 needs MAX_INCLUDE_DEPTH + 1 hops and fails deterministically.
        let err =
            resolve_includes(Some("n0"), &chain["n0"], MAX_INCLUDE_DEPTH, loader).unwrap_err();
        match err {
            IncludeError::MaxDepthExceeded {
                name,
                max_depth,
                chain: trace,
            } => {
                assert_eq!(name, format!("n{}", MAX_INCLUDE_DEPTH + 1));
                assert_eq!(max_depth, MAX_INCLUDE_DEPTH);
                assert_eq!(trace.len(), MAX_INCLUDE_DEPTH + 2);
            }
            other => panic!("expected MaxDepthExceeded, got {other:?}"),
        }

        // Exponential DAG blowup hits MAX_INCLUDED_BYTES guard rather than exhausting memory.
        let mut bomb = HashMap::new();
        bomb.insert("leaf".to_string(), "x".repeat(4096));
        for level in 0..8 {
            let child = if level == 0 {
                "leaf".to_string()
            } else {
                format!("b{}", level - 1)
            };
            bomb.insert(
                format!("b{level}"),
                format!("{{{{> {child}}}}}{{{{> {child}}}}}{{{{> {child}}}}}"),
            );
        }
        let bomb_err = resolve_includes(Some("b7"), &bomb["b7"], MAX_INCLUDE_DEPTH, |name| {
            bomb.get(name).cloned().ok_or_else(|| "missing".into())
        })
        .unwrap_err();
        assert_eq!(
            bomb_err,
            IncludeError::SizeLimitExceeded {
                max_bytes: MAX_INCLUDED_BYTES
            }
        );

        // Missing or invalid include targets fail cleanly.
        let missing =
            resolve_includes(Some("root"), "{{> missing}}", MAX_INCLUDE_DEPTH, loader).unwrap_err();
        assert!(matches!(missing, IncludeError::LoadFailed { .. }));

        let invalid = resolve_includes(Some("root"), "{{> ../secret}}", MAX_INCLUDE_DEPTH, loader)
            .unwrap_err();
        assert!(matches!(invalid, IncludeError::InvalidName { .. }));
    }

    #[test]
    fn traces_include_chain_resolved_vars_defaults_and_output_stats() {
        let prompts: HashMap<&str, &str> = HashMap::from([
            (
                "leaf",
                "Leaf env={{env|staging}} and focus={{FOCUS=security}}.",
            ),
            ("mid", "Mid $1 -> {{> leaf}}"),
        ]);
        let root = "Root {{FILE}} ($ARGUMENTS) {{env|staging}} {{NOTES?}}\n{{> mid}}";
        let named = HashMap::from([("FILE".to_string(), "src/auth.rs".to_string())]);

        let trace = expand_with_includes_traced(
            "root",
            root,
            "first-arg FOCUS=perf",
            &named,
            MAX_INCLUDE_DEPTH,
            |dep| {
                prompts
                    .get(dep)
                    .map(|body| (*body).to_string())
                    .ok_or_else(|| format!("prompt '{dep}' was not found"))
            },
        )
        .unwrap();

        let plain = expand_with_includes(
            Some("root"),
            root,
            "first-arg FOCUS=perf",
            &named,
            MAX_INCLUDE_DEPTH,
            |dep| {
                prompts
                    .get(dep)
                    .map(|body| (*body).to_string())
                    .ok_or_else(|| format!("prompt '{dep}' was not found"))
            },
        )
        .unwrap();
        assert_eq!(trace.rendered, plain.text);
        assert_eq!(trace.unresolved, plain.unresolved);

        assert_eq!(trace.include_chain.len(), 2);
        assert_eq!(trace.include_chain[0].from, "root");
        assert_eq!(trace.include_chain[0].target, "mid");
        assert_eq!(trace.include_chain[0].depth, 1);
        assert_eq!(trace.include_chain[1].from, "mid");
        assert_eq!(trace.include_chain[1].target, "leaf");
        assert_eq!(trace.include_chain[1].depth, 2);

        assert_eq!(
            trace.resolved_named,
            vec![
                ResolvedVar {
                    name: "FILE".into(),
                    value: "src/auth.rs".into(),
                    source: VarSource::Named,
                    occurrences: 1,
                },
                ResolvedVar {
                    name: "env".into(),
                    value: "staging".into(),
                    source: VarSource::Default,
                    occurrences: 2,
                },
                ResolvedVar {
                    name: "FOCUS".into(),
                    value: "perf".into(),
                    source: VarSource::ArgumentToken,
                    occurrences: 1,
                },
            ]
        );
        assert_eq!(
            trace.defaults_used,
            vec![DefaultUsed {
                name: "env".into(),
                value: "staging".into(),
                occurrences: 2,
            }]
        );
        assert_eq!(
            trace.resolved_positional,
            vec![
                ResolvedPositional {
                    token: "$ARGUMENTS".into(),
                    value: "first-arg FOCUS=perf".into(),
                    occurrences: 1,
                },
                ResolvedPositional {
                    token: "$1".into(),
                    value: "first-arg".into(),
                    occurrences: 1,
                },
            ]
        );
        assert_eq!(trace.stats.bytes, trace.rendered.len());
        assert_eq!(trace.stats.chars, trace.rendered.chars().count());
        assert_eq!(trace.stats.lines, 2);
        assert_eq!(trace.stats.include_count, 2);
        assert_eq!(trace.stats.max_include_depth, 2);

        let human = format_render_trace_human(&trace);
        assert!(human.contains("Render trace: root"));
        assert!(human.contains("[depth 1] root -> mid"));
        assert!(human.contains("[depth 2] mid -> leaf"));
        assert!(human.contains("Defaults used (1):"));
        assert!(human.contains("Unresolved blanks: NOTES (optional)"));
    }
}

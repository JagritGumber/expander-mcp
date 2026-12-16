mod bundle;
mod completions;
mod diff;
mod doctor;
mod fmt;
#[cfg(test)]
mod fuzz_tests;
mod graph;
mod inspect;
mod lint;
mod mcp;
mod search;
mod setup;
mod stats;
mod store;
mod template;
mod validate;

use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::process::ExitCode;

use bundle::ConflictMode;
use store::{ListQuery, PromptMetadata, PromptStore};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("expander-mcp: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = env::args().skip(1);
    let command = args.next().unwrap_or_else(|| "serve".to_string());
    let rest: Vec<String> = args.collect();

    match command.as_str() {
        "serve" => {
            if !rest.is_empty() {
                return Err("usage: expander-mcp serve".into());
            }
            mcp::serve(PromptStore::from_environment()?)
        }
        "setup" => setup::run(&rest),
        "set" => cli_set(&rest),
        "get" | "expand" => cli_get(&rest),
        "render" => cli_render(&rest),
        "show" => cli_show(&rest),
        "inspect" => cli_inspect(&rest),
        "graph" => cli_graph(&rest),
        "fmt" => cli_fmt(&rest),
        "validate" => cli_validate(&rest),
        "stats" => cli_stats(&rest),
        "lint" => cli_lint(&rest),
        "search" => cli_search(&rest),
        "list" | "ls" => cli_list(&rest),
        "rename" | "mv" => cli_rename(&rest),
        "copy" | "cp" | "clone" => cli_copy(&rest),
        "history" => cli_history(&rest),
        "diff" => cli_diff(&rest),
        "restore" => cli_restore(&rest),
        "prune" => cli_prune(&rest),
        "doctor" => cli_doctor(&rest),
        "completions" => cli_completions(&rest),
        "export" => cli_export(&rest),
        "import" => cli_import(&rest),
        "delete" | "remove" | "rm" => cli_delete(&rest),
        "path" => {
            if !rest.is_empty() {
                return Err("usage: expander-mcp path".into());
            }
            println!("{}", PromptStore::from_environment()?.root().display());
            Ok(())
        }
        "help" | "--help" | "-h" => {
            print_help();
            Ok(())
        }
        "version" | "--version" | "-V" => {
            println!("expander-mcp {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        unknown => Err(format!(
            "unknown command '{unknown}'. Run 'expander-mcp help'."
        )),
    }
}

fn cli_set(args: &[String]) -> Result<(), String> {
    let Some(name) = args.first() else {
        return Err(
            "usage: expander-mcp set <name> [--tag <t> ...] [--description <d>] [<prompt...>] (or pipe prompt on stdin)"
                .into(),
        );
    };

    let mut tags: Vec<String> = Vec::new();
    let mut description: Option<String> = None;
    let mut index = 1;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            index += 1;
            break;
        } else if arg == "--tag" || arg == "-t" || arg == "--tags" {
            let value = take_flag_value(arg, args.get(index + 1))?;
            push_tag_values(&mut tags, value)?;
            index += 2;
        } else if let Some(value) = arg
            .strip_prefix("--tag=")
            .or_else(|| arg.strip_prefix("--tags="))
        {
            push_tag_values(&mut tags, require_non_empty_value("--tag", value)?)?;
            index += 1;
        } else if arg == "--description" || arg == "-d" {
            description = Some(take_flag_value(arg, args.get(index + 1))?.to_string());
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--description=") {
            description = Some(require_non_empty_value("--description", value)?.to_string());
            index += 1;
        } else {
            break;
        }
    }

    let content = if index < args.len() {
        args[index..].join(" ")
    } else {
        let mut content = String::new();
        io::stdin()
            .read_to_string(&mut content)
            .map_err(|error| format!("could not read prompt from stdin: {error}"))?;
        content
    };

    if content.trim().is_empty() {
        return Err("prompt content cannot be empty".into());
    }

    let store = PromptStore::from_environment()?;
    if !tags.is_empty() || description.is_some() {
        let existing = store::parse_document(&content);
        let mut combined_tags = existing.metadata.tags;
        combined_tags.extend(tags);
        let metadata = PromptMetadata {
            tags: store::normalize_tags(combined_tags)?,
            description: description.or(existing.metadata.description),
        };
        store.set_with_metadata(name, &existing.body, &metadata, None)?;
    } else {
        store.set(name, &content)?;
    }
    println!("Saved '{name}'.");
    Ok(())
}

fn extract_shell_named_args(extra: &[String]) -> (String, HashMap<String, String>) {
    let arguments = extra.join(" ");
    // Preserve shell-quoted `KEY=value with spaces` arguments that the shell
    // already unquoted into a single argv element.
    let mut named = HashMap::new();
    for arg in extra {
        if let Some((key, value)) = arg.split_once('=') {
            if template::is_valid_param_name(key)
                && value.chars().any(char::is_whitespace)
                && !((value.starts_with('"') && value.ends_with('"') && value.len() >= 2)
                    || (value.starts_with('\'') && value.ends_with('\'') && value.len() >= 2))
            {
                named.insert(key.to_string(), value.to_string());
            }
        }
    }
    (arguments, named)
}

fn cli_get(args: &[String]) -> Result<(), String> {
    let Some(name) = args.first() else {
        return Err("usage: expander-mcp get <name> [arguments...]".into());
    };
    let store = PromptStore::from_environment()?;
    let extra = args.get(1..).unwrap_or_default();
    let (arguments, named) = extract_shell_named_args(extra);
    let expansion = store.expand_prompt(name, &arguments, &named)?;
    print!("{}", expansion.text);
    if !expansion.text.ends_with('\n') {
        println!();
    }
    if !expansion.unresolved.is_empty() {
        let blanks: Vec<String> = expansion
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
        eprintln!("unfilled: {} (pass NAME=value to fill)", blanks.join(", "));
    }
    Ok(())
}

fn cli_render(args: &[String]) -> Result<(), String> {
    let mut name: Option<String> = None;
    let mut trace_mode = false;
    let mut as_json = false;
    let mut extra: Vec<String> = Vec::new();
    let mut passthrough = false;

    for arg in args {
        if passthrough {
            extra.push(arg.clone());
            continue;
        }
        match arg.as_str() {
            "--" => passthrough = true,
            "--trace" => trace_mode = true,
            "--json" => as_json = true,
            value if value.starts_with('-') => {
                return Err(format!("unknown argument '{value}' for render"));
            }
            _ => {
                if name.is_none() {
                    name = Some(arg.clone());
                } else {
                    extra.push(arg.clone());
                }
            }
        }
    }

    let Some(name) = name else {
        return Err(
            "usage: expander-mcp render <name> [--trace] [--json] [--] [arguments...]".into(),
        );
    };

    let store = PromptStore::from_environment()?;
    let (arguments, named) = extract_shell_named_args(&extra);
    let trace = store.render_traced(&name, &arguments, &named)?;

    if trace_mode {
        if as_json {
            println!(
                "{}",
                serde_json::to_string_pretty(&trace)
                    .map_err(|error| format!("could not encode render trace: {error}"))?
            );
        } else {
            print!("{}", template::format_render_trace_human(&trace));
        }
    } else if as_json {
        let payload = json!({
            "name": trace.name,
            "rendered": trace.rendered,
            "unresolved": trace.unresolved,
            "stats": trace.stats,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|error| format!("could not encode render output: {error}"))?
        );
    } else {
        print!("{}", trace.rendered);
        if !trace.rendered.ends_with('\n') {
            println!();
        }
        if !trace.unresolved.is_empty() {
            let blanks: Vec<String> = trace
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
            eprintln!("unfilled: {} (pass NAME=value to fill)", blanks.join(", "));
        }
    }
    Ok(())
}

fn cli_show(args: &[String]) -> Result<(), String> {
    let [name] = args else {
        return Err("usage: expander-mcp show <name>".into());
    };
    let doc = PromptStore::from_environment()?.get_document(name)?;
    print!("{}", doc.body);
    if !doc.body.ends_with('\n') {
        println!();
    }

    if let Some(description) = doc.metadata.description.as_deref() {
        println!("\nDescription: {description}");
    }
    if !doc.metadata.tags.is_empty() {
        println!("\nTags: {}", doc.metadata.tags.join(", "));
    }

    let blanks = template::placeholders(&doc.body);
    let positional = template::positional(&doc.body);
    if blanks.is_empty() && positional.is_empty() {
        println!("\nNo blanks.");
    }
    if !blanks.is_empty() {
        println!("\nBlanks:");
        let rows: Vec<(&str, String, &str)> = blanks
            .iter()
            .map(|blank| {
                let kind = match (&blank.default, blank.required) {
                    (Some(default), _) => format!("default: {default}"),
                    (None, true) => "required".to_string(),
                    (None, false) => "optional".to_string(),
                };
                (
                    blank.name.as_str(),
                    kind,
                    blank.hint.as_deref().unwrap_or_default(),
                )
            })
            .collect();
        let name_width = rows.iter().map(|row| row.0.len()).max().unwrap_or(0);
        let kind_width = rows
            .iter()
            .map(|row| row.1.chars().count())
            .max()
            .unwrap_or(0);
        for (name, kind, hint) in rows {
            let line = format!("  {name:<name_width$}  {kind:<kind_width$}  {hint}");
            println!("{}", line.trim_end());
        }
    }
    if !positional.is_empty() {
        println!("\nPositional: {}", positional.join(", "));
    }
    let included = template::includes(&doc.body);
    if !included.is_empty() {
        println!("\nIncludes: {}", included.join(", "));
    }
    let issues = template::validate_template(&doc.body);
    if !issues.is_empty() {
        println!("\nTemplate warnings:");
        for issue in issues {
            println!("  {}: {}", issue.token, issue.message);
        }
    }
    Ok(())
}

fn cli_inspect(args: &[String]) -> Result<(), String> {
    let mut name: Option<&str> = None;
    let mut as_json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => as_json = true,
            value if value.starts_with('-') => {
                return Err(format!("unknown argument '{value}' for inspect"));
            }
            value => {
                if name.is_some() {
                    return Err("usage: expander-mcp inspect <name> [--json]".into());
                }
                name = Some(value);
            }
        }
    }
    let Some(name) = name else {
        return Err("usage: expander-mcp inspect <name> [--json]".into());
    };

    let store = PromptStore::from_environment()?;
    let report = inspect::inspect_prompt(&store, name)?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|error| format!("could not encode inspect output: {error}"))?
        );
    } else {
        print!("{}", inspect::format_human(&report));
    }
    Ok(())
}

fn cli_graph(args: &[String]) -> Result<(), String> {
    let mut name: Option<&str> = None;
    let mut as_json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => as_json = true,
            value if value.starts_with('-') => {
                return Err(format!("unknown argument '{value}' for graph"));
            }
            value => {
                if name.is_some() {
                    return Err("usage: expander-mcp graph [<name>] [--json]".into());
                }
                name = Some(value);
            }
        }
    }

    let store = PromptStore::from_environment()?;
    let report = graph::analyze_graph(&store, name)?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|error| format!("could not encode graph report: {error}"))?
        );
    } else {
        print!("{}", graph::format_human(&report));
    }
    Ok(())
}

fn cli_fmt(args: &[String]) -> Result<(), String> {
    let mut name: Option<&str> = None;
    let mut check = false;
    let mut as_json = false;
    for arg in args {
        match arg.as_str() {
            "--check" => check = true,
            "--json" => as_json = true,
            value if value.starts_with('-') => {
                return Err(format!("unknown argument '{value}' for fmt"));
            }
            value => {
                if name.is_some() {
                    return Err("usage: expander-mcp fmt [<name>] [--check] [--json]".into());
                }
                name = Some(value);
            }
        }
    }

    let store = PromptStore::from_environment()?;
    let report = fmt::format_store(&store, name, check)?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|error| format!("could not encode fmt report: {error}"))?
        );
    } else {
        print!("{}", fmt::format_human(&report));
    }

    if check && !report.all_formatted {
        return Err(format!(
            "{} prompt(s) require formatting",
            report.changed_count
        ));
    }
    Ok(())
}

fn cli_validate(args: &[String]) -> Result<(), String> {
    let mut name: Option<String> = None;
    let mut strict = false;
    let mut as_json = false;
    let mut types: BTreeMap<String, String> = BTreeMap::new();
    let mut extra: Vec<String> = Vec::new();
    let mut passthrough = false;

    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if passthrough {
            extra.push(arg.to_string());
            index += 1;
            continue;
        }
        if arg == "--" {
            passthrough = true;
            index += 1;
        } else if arg == "--strict" {
            strict = true;
            index += 1;
        } else if arg == "--json" {
            as_json = true;
            index += 1;
        } else if arg == "--type" {
            let raw = take_flag_value("--type", args.get(index + 1))?;
            let (key, spec) = validate::parse_type_flag(raw)?;
            types.insert(key, spec);
            index += 2;
        } else if let Some(raw) = arg.strip_prefix("--type=") {
            let (key, spec) = validate::parse_type_flag(require_non_empty_value("--type", raw)?)?;
            types.insert(key, spec);
            index += 1;
        } else if arg.starts_with('-') {
            return Err(format!("unknown argument '{arg}' for validate"));
        } else if name.is_none() {
            name = Some(arg.to_string());
            index += 1;
        } else {
            extra.push(arg.to_string());
            index += 1;
        }
    }

    let Some(name) = name else {
        return Err(
            "usage: expander-mcp validate <name> [--type <KEY=TYPE> ...] [--strict] [--json] [--] [arguments...]"
                .into(),
        );
    };

    let store = PromptStore::from_environment()?;
    let (arguments, named) = extract_shell_named_args(&extra);
    let report = validate::validate_prompt(
        &store,
        &validate::ValidateOptions {
            name: &name,
            arguments: &arguments,
            named: &named,
            types: &types,
            strict,
        },
    )?;

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|error| format!("could not encode validate report: {error}"))?
        );
    } else {
        print!("{}", validate::format_human(&report));
    }

    if !report.valid {
        if report.errors > 0 {
            return Err(format!(
                "validation failed for '{}': {} error(s), {} warning(s)",
                report.name, report.errors, report.warnings
            ));
        }
        return Err(format!(
            "validation failed for '{}' under --strict: {} warning(s)",
            report.name, report.warnings
        ));
    }
    Ok(())
}

fn cli_stats(args: &[String]) -> Result<(), String> {
    let mut as_json = false;
    for arg in args {
        if arg == "--json" {
            as_json = true;
        } else {
            return Err("usage: expander-mcp stats [--json]".into());
        }
    }

    let store = PromptStore::from_environment()?;
    let report = stats::collect_stats(&store)?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|error| format!("could not encode stats report: {error}"))?
        );
    } else {
        print!("{}", stats::format_human(&report));
    }
    Ok(())
}

fn cli_lint(args: &[String]) -> Result<(), String> {
    let mut name: Option<&str> = None;
    let mut as_json = false;
    let mut strict = false;
    for arg in args {
        match arg.as_str() {
            "--json" => as_json = true,
            "--strict" => strict = true,
            value if value.starts_with('-') => {
                return Err(format!("unknown argument '{value}' for lint"));
            }
            value => {
                if name.is_some() {
                    return Err("usage: expander-mcp lint [<name>] [--strict] [--json]".into());
                }
                name = Some(value);
            }
        }
    }

    let store = PromptStore::from_environment()?;
    let report = lint::lint_store(&store, name)?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|error| format!("could not encode lint report: {error}"))?
        );
    } else {
        print!("{}", lint::format_human(&report));
    }

    if report.summary.errors > 0 {
        return Err(format!("lint found {} error(s)", report.summary.errors));
    }
    if strict && report.summary.warnings > 0 {
        return Err(format!(
            "lint found {} warning(s) under --strict",
            report.summary.warnings
        ));
    }
    Ok(())
}

fn cli_search(args: &[String]) -> Result<(), String> {
    let mut query_parts: Vec<String> = Vec::new();
    let mut tags: Vec<String> = Vec::new();
    let mut limit: Option<usize> = None;
    let mut as_json = false;
    let mut passthrough = false;

    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if passthrough {
            query_parts.push(arg.to_string());
            index += 1;
            continue;
        }
        if arg == "--" {
            passthrough = true;
            index += 1;
        } else if arg == "--json" {
            as_json = true;
            index += 1;
        } else if arg == "--tag" || arg == "-t" {
            let value = take_flag_value(arg, args.get(index + 1))?;
            push_tag_values(&mut tags, value)?;
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--tag=") {
            push_tag_values(&mut tags, require_non_empty_value("--tag", value)?)?;
            index += 1;
        } else if arg == "--limit" {
            let value = args
                .get(index + 1)
                .ok_or_else(|| "missing value for --limit".to_string())?;
            limit = Some(parse_positive_usize("--limit", value)?);
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--limit=") {
            limit = Some(parse_positive_usize("--limit", value)?);
            index += 1;
        } else if arg.starts_with('-') {
            return Err(format!("unknown argument '{arg}' for search"));
        } else {
            query_parts.push(arg.to_string());
            index += 1;
        }
    }

    let query = query_parts.join(" ");
    if query.trim().is_empty() {
        return Err(
            "usage: expander-mcp search <query...> [--tag <t> ...] [--limit <n>] [--json]".into(),
        );
    }

    let store = PromptStore::from_environment()?;
    let report = search::search_prompts(
        &store,
        &search::SearchOptions {
            query: &query,
            tags: &tags,
            limit,
        },
    )?;

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|error| format!("could not encode search output: {error}"))?
        );
    } else {
        print!("{}", search::format_human(&report));
    }
    Ok(())
}

fn cli_list(args: &[String]) -> Result<(), String> {
    let mut prefix: Option<String> = None;
    let mut query: Option<String> = None;
    let mut tags: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut limit: Option<usize> = None;
    let mut as_json = false;

    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--json" {
            as_json = true;
            index += 1;
        } else if arg == "--prefix" {
            prefix = Some(take_flag_value("--prefix", args.get(index + 1))?.to_string());
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--prefix=") {
            prefix = Some(require_non_empty_value("--prefix", value)?.to_string());
            index += 1;
        } else if arg == "--query" {
            query = Some(take_flag_value("--query", args.get(index + 1))?.to_string());
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--query=") {
            query = Some(require_non_empty_value("--query", value)?.to_string());
            index += 1;
        } else if arg == "--tag" || arg == "-t" {
            let value = take_flag_value(arg, args.get(index + 1))?;
            push_tag_values(&mut tags, value)?;
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--tag=") {
            push_tag_values(&mut tags, require_non_empty_value("--tag", value)?)?;
            index += 1;
        } else if arg == "--cursor" {
            cursor = Some(take_flag_value("--cursor", args.get(index + 1))?.to_string());
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--cursor=") {
            cursor = Some(require_non_empty_value("--cursor", value)?.to_string());
            index += 1;
        } else if arg == "--limit" {
            let value = args
                .get(index + 1)
                .ok_or_else(|| "missing value for --limit".to_string())?;
            limit = Some(parse_positive_usize("--limit", value)?);
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--limit=") {
            limit = Some(parse_positive_usize("--limit", value)?);
            index += 1;
        } else {
            return Err(
                "usage: expander-mcp list [--prefix <p>] [--query <q>] [--tag <t> ...] [--limit <n>] [--cursor <c>] [--json]"
                    .into(),
            );
        }
    }

    let page = PromptStore::from_environment()?.list_page(&ListQuery {
        prefix: prefix.as_deref(),
        query: query.as_deref(),
        tags: &tags,
        cursor: cursor.as_deref(),
        limit,
    })?;

    if as_json {
        let summaries: Vec<_> = page
            .entries
            .into_iter()
            .map(|entry| entry.summary)
            .collect();
        let mut payload = json!({
            "prompts": summaries,
            "total": page.total_matched,
        });
        if let Some(next_cursor) = page.next_cursor {
            payload["nextCursor"] = json!(next_cursor);
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|error| format!("could not encode list output: {error}"))?
        );
        return Ok(());
    }

    for entry in page.entries {
        let prompt = entry.summary;
        let tag_suffix = if prompt.tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", prompt.tags.join(", "))
        };
        if prompt.description.is_empty() {
            println!("{}{tag_suffix}", prompt.name);
        } else {
            println!("{:<24} {}{tag_suffix}", prompt.name, prompt.description);
        }
    }
    if let Some(next_cursor) = page.next_cursor {
        println!("nextCursor: {next_cursor}");
    }
    Ok(())
}

fn cli_delete(args: &[String]) -> Result<(), String> {
    let [name] = args else {
        return Err("usage: expander-mcp delete <name>".into());
    };
    PromptStore::from_environment()?.delete(name)?;
    println!("Deleted '{name}'.");
    Ok(())
}

fn parse_two_name_transfer_args<'a>(
    command: &str,
    args: &'a [String],
) -> Result<(&'a str, &'a str, bool, bool), String> {
    let mut names: Vec<&'a str> = Vec::new();
    let mut force = false;
    let mut as_json = false;

    for arg in args {
        match arg.as_str() {
            "--force" | "-f" => force = true,
            "--json" => as_json = true,
            value if value.starts_with('-') => {
                return Err(format!("unknown argument '{value}' for {command}"));
            }
            value => names.push(value),
        }
    }

    let [from, to] = names.as_slice() else {
        return Err(format!(
            "usage: expander-mcp {command} <from> <to> [--force] [--json]"
        ));
    };
    Ok((*from, *to, force, as_json))
}

fn cli_rename(args: &[String]) -> Result<(), String> {
    let (from, to, force, as_json) = parse_two_name_transfer_args("rename", args)?;
    let outcome = PromptStore::from_environment()?.rename(from, to, force)?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&outcome)
                .map_err(|error| format!("could not encode rename output: {error}"))?
        );
    } else if outcome.overwritten {
        println!(
            "Renamed '{}' to '{}' (replaced existing '{}').",
            outcome.from, outcome.to, outcome.to
        );
    } else {
        println!("Renamed '{}' to '{}'.", outcome.from, outcome.to);
    }
    Ok(())
}

fn cli_copy(args: &[String]) -> Result<(), String> {
    let (from, to, force, as_json) = parse_two_name_transfer_args("copy", args)?;
    let outcome = PromptStore::from_environment()?.copy(from, to, force)?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&outcome)
                .map_err(|error| format!("could not encode copy output: {error}"))?
        );
    } else if outcome.overwritten {
        println!(
            "Copied '{}' to '{}' (replaced existing '{}').",
            outcome.from, outcome.to, outcome.to
        );
    } else {
        println!("Copied '{}' to '{}'.", outcome.from, outcome.to);
    }
    Ok(())
}

fn cli_history(args: &[String]) -> Result<(), String> {
    let Some(name) = args.first().filter(|arg| !arg.starts_with('-')) else {
        return Err("usage: expander-mcp history <name> [--limit <n>] [--json]".into());
    };

    let mut limit: Option<usize> = None;
    let mut as_json = false;
    let mut index = 1;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--json" {
            as_json = true;
            index += 1;
        } else if arg == "--limit" {
            let value = args
                .get(index + 1)
                .ok_or_else(|| "missing value for --limit".to_string())?;
            limit = Some(parse_positive_usize("--limit", value)?);
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--limit=") {
            limit = Some(parse_positive_usize("--limit", value)?);
            index += 1;
        } else {
            return Err(format!("unknown argument '{arg}' for history"));
        }
    }

    let store = PromptStore::from_environment()?;
    let revisions = store.history(name, limit)?;
    let current_version = store.get(name).ok().map(|content| store::version(&content));

    if as_json {
        let payload = json!({
            "name": name,
            "current_version": current_version,
            "revisions": revisions,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|error| format!("could not encode history output: {error}"))?
        );
        return Ok(());
    }

    if revisions.is_empty() {
        println!("No backup history for '{name}'.");
        return Ok(());
    }

    for rev in revisions {
        if rev.description.is_empty() {
            println!("{}  {}B", rev.revision, rev.bytes);
        } else {
            println!("{}  {}B  {}", rev.revision, rev.bytes, rev.description);
        }
    }
    Ok(())
}

fn cli_restore(args: &[String]) -> Result<(), String> {
    let Some(name) = args.first().filter(|arg| !arg.starts_with('-')) else {
        return Err(
            "usage: expander-mcp restore <name> [--revision <id>] [--expected-version <ver>] [--json]"
                .into(),
        );
    };

    let mut revision: Option<String> = None;
    let mut expected_version: Option<String> = None;
    let mut as_json = false;
    let mut index = 1;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--json" {
            as_json = true;
            index += 1;
        } else if arg == "--revision" {
            let value = take_flag_value("--revision", args.get(index + 1))?;
            revision = Some(value.to_string());
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--revision=") {
            revision = Some(require_non_empty_flag("--revision", value)?.to_string());
            index += 1;
        } else if arg == "--expected-version" {
            let value = take_flag_value("--expected-version", args.get(index + 1))?;
            expected_version = Some(value.to_string());
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--expected-version=") {
            expected_version =
                Some(require_non_empty_flag("--expected-version", value)?.to_string());
            index += 1;
        } else {
            return Err(format!("unknown argument '{arg}' for restore"));
        }
    }

    let outcome = PromptStore::from_environment()?.restore_checked(
        name,
        revision.as_deref(),
        expected_version.as_deref(),
    )?;

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&outcome)
                .map_err(|error| format!("could not encode restore output: {error}"))?
        );
    } else {
        println!(
            "Restored '{}' from {} (version {}).",
            outcome.name, outcome.restored_from, outcome.version
        );
    }
    Ok(())
}

fn cli_prune(args: &[String]) -> Result<(), String> {
    let mut name: Option<String> = None;
    let mut keep: Option<usize> = None;
    let mut dry_run = false;
    let mut as_json = false;

    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--dry-run" {
            dry_run = true;
            index += 1;
        } else if arg == "--json" {
            as_json = true;
            index += 1;
        } else if arg == "--keep" || arg == "-k" {
            let value = args
                .get(index + 1)
                .ok_or_else(|| format!("missing value for {arg}"))?;
            keep = Some(parse_usize(arg, value)?);
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--keep=") {
            keep = Some(parse_usize("--keep", value)?);
            index += 1;
        } else if arg.starts_with('-') {
            return Err(format!("unknown argument '{arg}' for prune"));
        } else if name.is_none() {
            name = Some(arg.to_string());
            index += 1;
        } else {
            return Err(
                "usage: expander-mcp prune [<name>] --keep <n> [--dry-run] [--json]".into(),
            );
        }
    }

    let Some(keep) = keep else {
        return Err(
            "missing required flag --keep <n>; usage: expander-mcp prune [<name>] --keep <n> [--dry-run] [--json]"
                .into(),
        );
    };

    let report = PromptStore::from_environment()?.prune_backups(name.as_deref(), keep, dry_run)?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|error| format!("could not encode prune report: {error}"))?
        );
        return Ok(());
    }

    if report.total_pruned == 0 {
        if report.dry_run {
            println!(
                "Dry run (keep={}): no older backup snapshots to prune across {} prompt(s) ({} kept).",
                report.keep, report.prompts_scanned, report.total_kept
            );
        } else {
            println!(
                "No older backup snapshots to prune across {} prompt(s) ({} kept).",
                report.prompts_scanned, report.total_kept
            );
        }
        return Ok(());
    }

    for entry in &report.prompts {
        if entry.pruned > 0 {
            let verb = if report.dry_run {
                "would prune"
            } else {
                "pruned"
            };
            println!(
                "  {}: {verb} {} older snapshot(s), kept {} ({}B)",
                entry.name, entry.pruned, entry.kept, entry.reclaimed_bytes
            );
        }
    }
    if report.dry_run {
        println!(
            "Dry run (keep={}): would prune {} snapshot(s) across {} prompt(s), keeping {} ({}B reclaimable).",
            report.keep,
            report.total_pruned,
            report.prompts_pruned,
            report.total_kept,
            report.reclaimed_bytes
        );
    } else {
        println!(
            "Pruned {} older snapshot(s) across {} prompt(s), kept {} ({}B reclaimed).",
            report.total_pruned, report.prompts_pruned, report.total_kept, report.reclaimed_bytes
        );
    }
    Ok(())
}

fn cli_export(args: &[String]) -> Result<(), String> {
    let mut output_path: Option<String> = None;
    let mut prefix: Option<String> = None;
    let mut query: Option<String> = None;
    let mut tags: Vec<String> = Vec::new();

    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--output" || arg == "-o" {
            output_path = Some(take_flag_value(arg, args.get(index + 1))?.to_string());
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--output=") {
            output_path = Some(require_non_empty_value("--output", value)?.to_string());
            index += 1;
        } else if arg == "--prefix" {
            prefix = Some(take_flag_value("--prefix", args.get(index + 1))?.to_string());
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--prefix=") {
            prefix = Some(require_non_empty_value("--prefix", value)?.to_string());
            index += 1;
        } else if arg == "--query" {
            query = Some(take_flag_value("--query", args.get(index + 1))?.to_string());
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--query=") {
            query = Some(require_non_empty_value("--query", value)?.to_string());
            index += 1;
        } else if arg == "--tag" || arg == "-t" {
            let value = take_flag_value(arg, args.get(index + 1))?;
            push_tag_values(&mut tags, value)?;
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--tag=") {
            push_tag_values(&mut tags, require_non_empty_value("--tag", value)?)?;
            index += 1;
        } else {
            return Err(
                "usage: expander-mcp export [--output <path>] [--prefix <p>] [--query <q>] [--tag <t> ...]"
                    .into(),
            );
        }
    }

    let store = PromptStore::from_environment()?;
    let exported = bundle::export_bundle(&store, prefix.as_deref(), query.as_deref(), &tags)?;
    let mut encoded = serde_json::to_string_pretty(&exported)
        .map_err(|error| format!("could not encode export bundle: {error}"))?;
    encoded.push('\n');

    if let Some(path_str) = output_path {
        let destination = Path::new(&path_str);
        if let Ok(meta) = fs::symlink_metadata(destination) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "export destination '{}' cannot be a symbolic link",
                    destination.display()
                ));
            }
        }
        store::write_atomic(destination, encoded.as_bytes())?;
        println!(
            "Exported {} prompt(s) to {}.",
            exported.prompts.len(),
            destination.display()
        );
    } else {
        print!("{encoded}");
    }
    Ok(())
}

fn cli_import(args: &[String]) -> Result<(), String> {
    let mut input_path: Option<String> = None;
    let mut conflict_mode = ConflictMode::Fail;
    let mut dry_run = false;
    let mut as_json = false;

    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--dry-run" {
            dry_run = true;
            index += 1;
        } else if arg == "--json" {
            as_json = true;
            index += 1;
        } else if arg == "--on-conflict" {
            let value = take_flag_value("--on-conflict", args.get(index + 1))?;
            conflict_mode = ConflictMode::parse(value)?;
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--on-conflict=") {
            conflict_mode = ConflictMode::parse(require_non_empty_value("--on-conflict", value)?)?;
            index += 1;
        } else if arg == "--input" || arg == "-i" {
            if input_path.is_some() {
                return Err("only one import input path may be specified".into());
            }
            input_path = Some(take_flag_value(arg, args.get(index + 1))?.to_string());
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--input=") {
            if input_path.is_some() {
                return Err("only one import input path may be specified".into());
            }
            input_path = Some(require_non_empty_value("--input", value)?.to_string());
            index += 1;
        } else if arg == "-" || !arg.starts_with('-') {
            if input_path.is_some() {
                return Err(
                    "usage: expander-mcp import [<path>] [--on-conflict skip|overwrite|fail] [--dry-run] [--json]"
                        .into(),
                );
            }
            input_path = Some(arg.to_string());
            index += 1;
        } else {
            return Err(format!("unknown argument '{arg}' for import"));
        }
    }

    let raw_json = match input_path.as_deref() {
        None | Some("-") => {
            let mut buffer = String::new();
            io::stdin()
                .read_to_string(&mut buffer)
                .map_err(|error| format!("could not read bundle from stdin: {error}"))?;
            buffer
        }
        Some(path_str) => {
            let source = Path::new(path_str);
            if let Ok(meta) = fs::symlink_metadata(source) {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "import source '{}' cannot be a symbolic link",
                        source.display()
                    ));
                }
            }
            fs::read_to_string(source)
                .map_err(|error| format!("could not read {}: {error}", source.display()))?
        }
    };

    let store = PromptStore::from_environment()?;
    let report = bundle::import_bundle(&store, &raw_json, conflict_mode, dry_run)?;

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|error| format!("could not encode import report: {error}"))?
        );
    } else if report.dry_run {
        println!(
            "Dry run (on-conflict={}): {} to import, {} to overwrite, {} to skip.",
            report.conflict_mode, report.imported, report.overwritten, report.skipped
        );
    } else {
        println!(
            "Imported {}, overwritten {}, skipped {}.",
            report.imported, report.overwritten, report.skipped
        );
    }
    Ok(())
}

fn cli_diff(args: &[String]) -> Result<(), String> {
    let Some(name) = args.first().filter(|arg| !arg.starts_with('-')) else {
        return Err(
            "usage: expander-mcp diff <name> [<revision>] [--revision <id>] [--against <id>] [--context <n>] [--json]"
                .into(),
        );
    };

    let mut revision: Option<String> = None;
    let mut against: Option<String> = None;
    let mut context = diff::DEFAULT_CONTEXT_LINES;
    let mut as_json = false;
    let mut index = 1;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--json" {
            as_json = true;
            index += 1;
        } else if arg == "--revision" || arg == "-r" {
            if revision.is_some() {
                return Err("only one --revision may be specified".into());
            }
            revision = Some(take_flag_value(arg, args.get(index + 1))?.to_string());
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--revision=") {
            if revision.is_some() {
                return Err("only one --revision may be specified".into());
            }
            revision = Some(require_non_empty_flag("--revision", value)?.to_string());
            index += 1;
        } else if arg == "--against" {
            against = Some(take_flag_value("--against", args.get(index + 1))?.to_string());
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--against=") {
            against = Some(require_non_empty_flag("--against", value)?.to_string());
            index += 1;
        } else if arg == "--context" || arg == "-U" {
            let value = args
                .get(index + 1)
                .ok_or_else(|| format!("missing value for {arg}"))?;
            context = parse_usize(arg, value)?;
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--context=") {
            context = parse_usize("--context", value)?;
            index += 1;
        } else if !arg.starts_with('-') && revision.is_none() {
            revision = Some(arg.to_string());
            index += 1;
        } else {
            return Err(format!("unknown argument '{arg}' for diff"));
        }
    }

    let result = PromptStore::from_environment()?.diff(
        name,
        revision.as_deref(),
        against.as_deref(),
        context,
    )?;

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&result)
                .map_err(|error| format!("could not encode diff output: {error}"))?
        );
    } else if result.identical {
        println!(
            "No differences between '{}' ({}) and {}.",
            result.name, result.base_revision, result.target_label
        );
    } else {
        print!("{}", result.unified);
    }
    Ok(())
}

fn cli_doctor(args: &[String]) -> Result<(), String> {
    let mut as_json = false;
    for arg in args {
        if arg == "--json" {
            as_json = true;
        } else {
            return Err("usage: expander-mcp doctor [--json]".into());
        }
    }

    let store = PromptStore::from_environment()?;
    let home = doctor::home_directory();
    let report = doctor::diagnose(&store, home.as_deref());

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|error| format!("could not encode doctor report: {error}"))?
        );
    } else {
        print!("{}", doctor::format_human(&report));
    }

    if !report.summary.healthy {
        return Err(format!("doctor found {} error(s)", report.summary.error));
    }
    Ok(())
}

fn cli_completions(args: &[String]) -> Result<(), String> {
    let [shell_arg] = args else {
        return Err("usage: expander-mcp completions <bash|zsh|fish>".into());
    };
    let shell = completions::Shell::parse(shell_arg)?;
    print!("{}", completions::generate(shell));
    Ok(())
}

fn push_tag_values(tags: &mut Vec<String>, raw: &str) -> Result<(), String> {
    for part in raw.split(',') {
        tags.push(store::normalize_tag(part)?);
    }
    Ok(())
}

fn take_flag_value<'a>(flag: &str, value: Option<&'a String>) -> Result<&'a str, String> {
    let Some(raw) = value.map(String::as_str) else {
        return Err(format!("missing value for {flag}"));
    };
    require_non_empty_flag(flag, raw)
}

fn require_non_empty_flag<'a>(flag: &str, value: &'a str) -> Result<&'a str, String> {
    if value.is_empty() || value.starts_with('-') {
        return Err(format!("invalid value for {flag}: '{value}'"));
    }
    Ok(value)
}

fn require_non_empty_value<'a>(flag: &str, value: &'a str) -> Result<&'a str, String> {
    if value.is_empty() {
        return Err(format!("invalid value for {flag}: cannot be empty"));
    }
    Ok(value)
}

fn parse_usize(flag: &str, value: &str) -> Result<usize, String> {
    value
        .parse::<usize>()
        .map_err(|_| format!("invalid integer for {flag}: '{value}'"))
}

fn parse_positive_usize(flag: &str, value: &str) -> Result<usize, String> {
    let parsed = parse_usize(flag, value)?;
    if parsed == 0 {
        return Err(format!("{flag} must be at least 1"));
    }
    Ok(parsed)
}

fn print_help() {
    println!(
        "expander-mcp {version}\n\
         Fast, local-first saved prompts for MCP agents.\n\n\
         Usage:\n\
           expander-mcp setup [options]       Detect, configure, and verify agent clients\n\
           expander-mcp set <name> <prompt>   Save or replace a prompt\n\
           expander-mcp get <name> [args]     Print an expanded prompt\n\
           expander-mcp render <name> [opts]  Render a prompt with optional --trace explain mode\n\
           expander-mcp show <name>           Print a prompt's template, tags, and blanks\n\
           expander-mcp inspect <name>        Inspect template variables, includes, and history\n\
           expander-mcp graph [name] [--json] Analyze include graph, cycles, and reverse dependents\n\
           expander-mcp fmt [name] [opts]     Canonicalize frontmatter, whitespace, and line endings\n\
           expander-mcp validate <name> [opts] Validate required params, includes, and argument types\n\
           expander-mcp stats [--json]        Report offline corpus, tag, depth, and backup metrics\n\
           expander-mcp lint [name] [opts]    Lint prompts for include, placeholder, and tag issues\n\
           expander-mcp search <query> [opts] Rank prompts by name, prefix, tag, and body matches\n\
           expander-mcp list [options]        List, filter, or paginate saved prompts\n\
           expander-mcp rename <from> <to>    Atomically rename a prompt and its history\n\
           expander-mcp copy <from> <to>      Atomically copy a prompt to a new name\n\
           expander-mcp history <name>        List saved backup revisions for a prompt\n\
           expander-mcp diff <name> [rev]     Diff current prompt against a backup revision\n\
           expander-mcp restore <name>        Restore a prompt from backup history\n\
           expander-mcp prune [name] [opts]   Prune older backup snapshots while keeping recent ones\n\
           expander-mcp export [options]      Export prompts as a JSON bundle\n\
           expander-mcp import [path] [opts]  Import prompts from a JSON bundle\n\
           expander-mcp doctor [--json]       Run read-only storage and client diagnostics\n\
           expander-mcp completions <shell>   Generate shell completions (bash, zsh, fish)\n\
           expander-mcp delete <name>         Delete a prompt\n\
           expander-mcp path                  Print the prompt directory\n\
           expander-mcp serve                 Run the stdio MCP server\n\n\
         Agent shortcuts:\n\
           /xp set review-prompt Review this change for regressions.\n\
           /xp review-prompt\n\
           /xp show review-prompt\n\n\
         Setup options:\n\
           --client <name>  Target a specific harness (repeatable)\n\
           --dry-run        Print a zero-write installation plan\n\
           --json           Emit machine-readable setup results\n\
           --force          Replace conflicting managed entries",
        version = env!("CARGO_PKG_VERSION")
    );
}

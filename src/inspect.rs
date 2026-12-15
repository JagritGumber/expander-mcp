use crate::store::{self, PromptStore};
use crate::template::{self, Placeholder, TemplateIssue};
use serde::Serialize;
use std::collections::BTreeMap;

/// Structured introspection summary of a saved prompt template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromptInspection {
    pub name: String,
    pub version: String,
    pub bytes: usize,
    pub lines: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub positional_arg_count: usize,
    pub uses_all_arguments: bool,
    pub positional: Vec<String>,
    pub named_variables: Vec<Placeholder>,
    pub defaults: BTreeMap<String, String>,
    pub includes: Vec<String>,
    pub missing_includes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_error: Option<String>,
    pub backup_history_count: usize,
    pub warnings: Vec<TemplateIssue>,
}

/// Inspects a saved prompt without modifying storage, reporting positional arg count,
/// named variables, defaults, tags, includes, backup history count, and template warnings.
pub fn inspect_prompt(store: &PromptStore, name: &str) -> Result<PromptInspection, String> {
    let doc = store.get_document(name)?;
    let version = store::version(&doc.raw);
    let bytes = doc.raw.len();
    let lines = doc.body.lines().count();

    let includes = template::includes(&doc.body);
    let mut missing_includes = Vec::new();
    for target in &includes {
        if !store.exists(target).unwrap_or(false) {
            missing_includes.push(target.clone());
        }
    }

    let (effective_body, include_error) = match store.resolve_body(name) {
        Ok(resolved) => (resolved, None),
        Err(error) => (doc.body.clone(), Some(error)),
    };

    let positional = template::positional(&effective_body);
    let positional_arg_count = positional
        .iter()
        .filter_map(|form| form.strip_prefix('$')?.parse::<usize>().ok())
        .max()
        .unwrap_or(0);
    let uses_all_arguments = positional
        .iter()
        .any(|form| form == "$ARGUMENTS" || form == "{{args}}");

    let named_variables = template::placeholders(&effective_body);
    let defaults: BTreeMap<String, String> = named_variables
        .iter()
        .filter_map(|var| {
            var.default
                .as_ref()
                .map(|default| (var.name.clone(), default.clone()))
        })
        .collect();

    let backup_history_count = store.history(name, None)?.len();
    let warnings = template::validate_template(&doc.body);

    Ok(PromptInspection {
        name: name.to_string(),
        version,
        bytes,
        lines,
        description: doc.metadata.description,
        tags: doc.metadata.tags,
        positional_arg_count,
        uses_all_arguments,
        positional,
        named_variables,
        defaults,
        includes,
        missing_includes,
        include_error,
        backup_history_count,
        warnings,
    })
}

/// Formats a human-readable introspection report for terminal output.
pub fn format_human(report: &PromptInspection) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Prompt: {} (version {}, {}B, {} line(s))\n",
        report.name, report.version, report.bytes, report.lines
    ));
    if let Some(description) = report.description.as_deref() {
        out.push_str(&format!("Description: {description}\n"));
    }
    if report.tags.is_empty() {
        out.push_str("Tags: (none)\n");
    } else {
        out.push_str(&format!("Tags: {}\n", report.tags.join(", ")));
    }
    if report.positional.is_empty() {
        out.push_str("Positional args: 0\n");
    } else {
        out.push_str(&format!(
            "Positional args: {} ({})\n",
            report.positional_arg_count,
            report.positional.join(", ")
        ));
    }
    if report.named_variables.is_empty() {
        out.push_str("Named variables: 0\n");
    } else {
        out.push_str(&format!(
            "Named variables ({}):\n",
            report.named_variables.len()
        ));
        let name_width = report
            .named_variables
            .iter()
            .map(|var| var.name.len())
            .max()
            .unwrap_or(0);
        for var in &report.named_variables {
            let kind = match (&var.default, var.required) {
                (Some(default), _) => format!("default: {default}"),
                (None, true) => "required".to_string(),
                (None, false) => "optional".to_string(),
            };
            let hint = var.hint.as_deref().unwrap_or_default();
            let line = format!("  {:<name_width$}  {kind}  {hint}", var.name);
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }
    if !report.defaults.is_empty() {
        let pairs: Vec<String> = report
            .defaults
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        out.push_str(&format!("Defaults: {}\n", pairs.join(", ")));
    }
    if report.includes.is_empty() {
        out.push_str("Includes: (none)\n");
    } else {
        out.push_str(&format!("Includes: {}\n", report.includes.join(", ")));
    }
    if !report.missing_includes.is_empty() {
        out.push_str(&format!(
            "Missing includes: {}\n",
            report.missing_includes.join(", ")
        ));
    }
    if let Some(err) = report.include_error.as_deref() {
        out.push_str(&format!("Include error: {err}\n"));
    }
    out.push_str(&format!(
        "Backup history: {} revision(s)\n",
        report.backup_history_count
    ));
    if !report.warnings.is_empty() {
        out.push_str(&format!("Warnings ({}):\n", report.warnings.len()));
        for issue in &report.warnings {
            out.push_str(&format!("  {}: {}\n", issue.token, issue.message));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::PromptMetadata;
    use std::env;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static INSPECT_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestStore(PromptStore);

    impl TestStore {
        fn new() -> Self {
            let seq = INSPECT_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            Self(PromptStore::new(env::temp_dir().join(format!(
                "expander-mcp-inspect-test-{}-{seq}",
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
    fn inspects_positional_named_defaults_tags_includes_and_backup_count() {
        let test = TestStore::new();
        let store = &test.0;

        store
            .set(
                "shared-rules",
                "Check {{env|staging}} and $2 for {{FOCUS=security: audit lens}}.",
            )
            .unwrap();

        let meta = PromptMetadata {
            tags: vec!["Security".into(), "rust".into()],
            description: Some("Full review template".into()),
        };
        store
            .set_with_metadata("review", "Draft v1 {{FILE}}", &meta, None)
            .unwrap();
        store
            .set_with_metadata(
                "review",
                "Inspect {{FILE: target path}} ($1 / $ARGUMENTS).\n{{> shared-rules}}\n{{NOTES?}}",
                &meta,
                None,
            )
            .unwrap();

        let report = inspect_prompt(store, "review").unwrap();
        assert_eq!(report.name, "review");
        assert_eq!(report.description.as_deref(), Some("Full review template"));
        assert_eq!(report.tags, vec!["rust", "security"]);
        assert_eq!(report.positional_arg_count, 2);
        assert!(report.uses_all_arguments);
        assert_eq!(report.positional, vec!["$1", "$ARGUMENTS", "$2"]);
        assert_eq!(report.includes, vec!["shared-rules"]);
        assert!(report.missing_includes.is_empty());
        assert!(report.include_error.is_none());
        assert_eq!(report.backup_history_count, 1);
        assert!(report.warnings.is_empty());

        let var_names: Vec<&str> = report
            .named_variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(var_names, vec!["FILE", "env", "FOCUS", "NOTES"]);
        assert_eq!(
            report.defaults,
            BTreeMap::from([
                ("FOCUS".to_string(), "security".to_string()),
                ("env".to_string(), "staging".to_string()),
            ])
        );

        let human = format_human(&report);
        assert!(human.contains("Prompt: review"));
        assert!(human.contains("Tags: rust, security"));
        assert!(human.contains("Positional args: 2 ($1, $ARGUMENTS, $2)"));
        assert!(human.contains("Includes: shared-rules"));
        assert!(human.contains("Backup history: 1 revision(s)"));
    }

    #[test]
    fn reports_missing_includes_cycles_and_template_warnings_without_failing() {
        let test = TestStore::new();
        let store = &test.0;

        store
            .set(
                "broken",
                "Check {{> missing-part}} {{env|dev}} {{env|prod}} {{> ../bad}}",
            )
            .unwrap();
        let report = inspect_prompt(store, "broken").unwrap();
        assert_eq!(report.includes, vec!["missing-part"]);
        assert_eq!(report.missing_includes, vec!["missing-part"]);
        assert!(report.include_error.is_some());
        assert_eq!(report.warnings.len(), 2);
        assert_eq!(report.backup_history_count, 0);

        store.set("cyc-a", "A {{> cyc-b}}").unwrap();
        store.set("cyc-b", "B {{> cyc-a}}").unwrap();
        let cyc_report = inspect_prompt(store, "cyc-a").unwrap();
        assert_eq!(cyc_report.includes, vec!["cyc-b"]);
        assert!(cyc_report.missing_includes.is_empty());
        assert!(
            cyc_report
                .include_error
                .as_deref()
                .is_some_and(|msg| msg.contains("include cycle detected"))
        );

        assert!(inspect_prompt(store, "does-not-exist").is_err());
    }
}

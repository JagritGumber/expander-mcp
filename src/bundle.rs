use crate::store::{self, ListQuery, PromptStore};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const BUNDLE_FORMAT: &str = "expander-mcp-bundle";
pub const BUNDLE_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictMode {
    Skip,
    Overwrite,
    Fail,
}

impl ConflictMode {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "skip" => Ok(Self::Skip),
            "overwrite" => Ok(Self::Overwrite),
            "fail" => Ok(Self::Fail),
            _ => Err(format!(
                "invalid conflict mode '{value}' (expected skip, overwrite, or fail)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Overwrite => "overwrite",
            Self::Fail => "fail",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundlePrompt {
    pub name: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptBundle {
    pub format: String,
    pub version: u32,
    pub prompts: Vec<BundlePrompt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportAction {
    Imported,
    Overwritten,
    Skipped,
    WouldImport,
    WouldOverwrite,
    WouldSkip,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportItemReport {
    pub name: String,
    pub action: ImportAction,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportReport {
    pub dry_run: bool,
    pub conflict_mode: &'static str,
    pub imported: usize,
    pub overwritten: usize,
    pub skipped: usize,
    pub items: Vec<ImportItemReport>,
}

pub fn export_bundle(
    store: &PromptStore,
    prefix: Option<&str>,
    query: Option<&str>,
    tags: &[String],
) -> Result<PromptBundle, String> {
    let page = store.list_page(&ListQuery {
        prefix,
        query,
        tags,
        cursor: None,
        limit: None,
    })?;
    let mut prompts = Vec::with_capacity(page.entries.len());
    for entry in page.entries {
        let Some(content) = entry.content else {
            return Err(format!(
                "cannot export prompt '{}': file is not valid UTF-8",
                entry.summary.name
            ));
        };
        let version = store::version(&content);
        prompts.push(BundlePrompt {
            name: entry.summary.name,
            prompt: content,
            version: Some(version),
        });
    }
    Ok(PromptBundle {
        format: BUNDLE_FORMAT.to_string(),
        version: BUNDLE_VERSION,
        prompts,
    })
}

pub fn import_bundle(
    store: &PromptStore,
    raw_json: &str,
    mode: ConflictMode,
    dry_run: bool,
) -> Result<ImportReport, String> {
    let bundle: PromptBundle =
        serde_json::from_str(raw_json).map_err(|error| format!("invalid bundle JSON: {error}"))?;
    if bundle.format != BUNDLE_FORMAT {
        return Err(format!(
            "unsupported bundle format '{}' (expected '{}')",
            bundle.format, BUNDLE_FORMAT
        ));
    }
    if bundle.version != BUNDLE_VERSION {
        return Err(format!(
            "unsupported bundle version {} (expected {})",
            bundle.version, BUNDLE_VERSION
        ));
    }

    // Validate every item and check conflicts before writing anything.
    let mut seen: HashSet<&str> = HashSet::with_capacity(bundle.prompts.len());
    let mut validated: Vec<(&BundlePrompt, String, bool)> =
        Vec::with_capacity(bundle.prompts.len());
    let mut conflicts: Vec<&str> = Vec::new();

    for item in &bundle.prompts {
        store::validate_name(&item.name)?;
        if !seen.insert(item.name.as_str()) {
            return Err(format!("duplicate prompt '{}' in bundle", item.name));
        }
        if item.prompt.trim().is_empty() {
            return Err(format!("prompt '{}' in bundle cannot be empty", item.name));
        }
        let computed = store::version(&item.prompt);
        if let Some(claimed) = item.version.as_deref() {
            if claimed != computed {
                return Err(format!(
                    "version mismatch for prompt '{}' in bundle: expected {computed}, got {claimed}",
                    item.name
                ));
            }
        }
        let exists = store.exists(&item.name)?;
        if exists && mode == ConflictMode::Fail {
            conflicts.push(item.name.as_str());
        }
        validated.push((item, computed, exists));
    }

    if !conflicts.is_empty() {
        return Err(format!(
            "import aborted due to existing prompt(s): {}",
            conflicts.join(", ")
        ));
    }

    let mut imported = 0;
    let mut overwritten = 0;
    let mut skipped = 0;
    let mut items = Vec::with_capacity(validated.len());

    for (item, version, exists) in validated {
        let action = match (exists, mode, dry_run) {
            (false, _, true) => {
                imported += 1;
                ImportAction::WouldImport
            }
            (false, _, false) => {
                store.set(&item.name, &item.prompt)?;
                imported += 1;
                ImportAction::Imported
            }
            (true, ConflictMode::Skip, true) => {
                skipped += 1;
                ImportAction::WouldSkip
            }
            (true, ConflictMode::Skip, false) => {
                skipped += 1;
                ImportAction::Skipped
            }
            (true, ConflictMode::Overwrite, true) => {
                overwritten += 1;
                ImportAction::WouldOverwrite
            }
            (true, ConflictMode::Overwrite, false) => {
                store.set(&item.name, &item.prompt)?;
                overwritten += 1;
                ImportAction::Overwritten
            }
            (true, ConflictMode::Fail, _) => unreachable!("conflicts already rejected"),
        };
        items.push(ImportItemReport {
            name: item.name.clone(),
            action,
            version,
        });
    }

    Ok(ImportReport {
        dry_run,
        conflict_mode: mode.as_str(),
        imported,
        overwritten,
        skipped,
        items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestStore(PromptStore);

    impl TestStore {
        fn new() -> Self {
            let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            Self(PromptStore::new(env::temp_dir().join(format!(
                "expander-mcp-bundle-test-{}-{seq}",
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
    fn exports_filtered_bundle_and_round_trips_cleanly() {
        let source = TestStore::new();
        source.0.set("code-review", "Review {{FILE}}.").unwrap();
        source.0.set("code-audit", "Audit for security.").unwrap();
        source.0.set("docs-guide", "Write docs.").unwrap();

        let bundle = export_bundle(&source.0, Some("code-"), None, &[]).unwrap();
        assert_eq!(bundle.format, BUNDLE_FORMAT);
        assert_eq!(bundle.version, BUNDLE_VERSION);
        assert_eq!(bundle.prompts.len(), 2);
        assert_eq!(bundle.prompts[0].name, "code-audit");
        assert_eq!(bundle.prompts[1].name, "code-review");

        let json = serde_json::to_string_pretty(&bundle).unwrap();
        let target = TestStore::new();

        // Dry run writes nothing.
        let plan = import_bundle(&target.0, &json, ConflictMode::Fail, true).unwrap();
        assert!(plan.dry_run);
        assert_eq!(plan.imported, 2);
        assert_eq!(plan.items[0].action, ImportAction::WouldImport);
        assert!(target.0.list().unwrap().is_empty());

        // Real import writes both prompts faithfully.
        let report = import_bundle(&target.0, &json, ConflictMode::Fail, false).unwrap();
        assert!(!report.dry_run);
        assert_eq!(report.imported, 2);
        assert_eq!(target.0.get("code-review").unwrap(), "Review {{FILE}}.");
        assert_eq!(target.0.get("code-audit").unwrap(), "Audit for security.");
    }

    #[test]
    fn enforces_fail_skip_and_overwrite_conflict_modes_with_backups() {
        let target = TestStore::new();
        target.0.set("existing", "Original content.").unwrap();

        let bundle_json = serde_json::to_string(&PromptBundle {
            format: BUNDLE_FORMAT.to_string(),
            version: BUNDLE_VERSION,
            prompts: vec![
                BundlePrompt {
                    name: "existing".to_string(),
                    prompt: "Updated content.".to_string(),
                    version: None,
                },
                BundlePrompt {
                    name: "fresh".to_string(),
                    prompt: "Brand new prompt.".to_string(),
                    version: Some(store::version("Brand new prompt.")),
                },
            ],
        })
        .unwrap();

        // Fail mode aborts before writing even the non-conflicting prompt.
        let fail_err =
            import_bundle(&target.0, &bundle_json, ConflictMode::Fail, false).unwrap_err();
        assert!(fail_err.contains("existing"), "unexpected: {fail_err}");
        assert_eq!(target.0.get("existing").unwrap(), "Original content.");
        assert!(target.0.get("fresh").is_err());

        // Skip mode keeps existing prompt and imports only the new one.
        let skipped = import_bundle(&target.0, &bundle_json, ConflictMode::Skip, false).unwrap();
        assert_eq!(skipped.imported, 1);
        assert_eq!(skipped.skipped, 1);
        assert_eq!(skipped.overwritten, 0);
        assert_eq!(target.0.get("existing").unwrap(), "Original content.");
        assert_eq!(target.0.get("fresh").unwrap(), "Brand new prompt.");

        // Overwrite dry-run plans overwrite without mutating.
        let overwrite_plan =
            import_bundle(&target.0, &bundle_json, ConflictMode::Overwrite, true).unwrap();
        assert_eq!(overwrite_plan.overwritten, 2);
        assert_eq!(target.0.get("existing").unwrap(), "Original content.");

        // Overwrite mode updates existing prompt and preserves backup history.
        let overwritten =
            import_bundle(&target.0, &bundle_json, ConflictMode::Overwrite, false).unwrap();
        assert_eq!(overwritten.overwritten, 2);
        assert_eq!(target.0.get("existing").unwrap(), "Updated content.");
        let hist = target.0.history("existing", None).unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].version, store::version("Original content."));
    }

    #[test]
    fn rejects_invalid_format_version_duplicates_checksums_and_corrupt_exports() {
        let store = TestStore::new();

        // Invalid format/version/duplicate/checksum/name all fail before writing.
        for bad in [
            r#"{"format":"other","version":1,"prompts":[]}"#,
            r#"{"format":"expander-mcp-bundle","version":99,"prompts":[]}"#,
            r#"{"format":"expander-mcp-bundle","version":1,"prompts":[{"name":"dup","prompt":"a"},{"name":"dup","prompt":"b"}]}"#,
            r#"{"format":"expander-mcp-bundle","version":1,"prompts":[{"name":"../bad","prompt":"a"}]}"#,
            r#"{"format":"expander-mcp-bundle","version":1,"prompts":[{"name":"ok","prompt":"   "}]}"#,
            r#"{"format":"expander-mcp-bundle","version":1,"prompts":[{"name":"ok","prompt":"real","version":"0000000000000000"}]}"#,
        ] {
            assert!(
                import_bundle(&store.0, bad, ConflictMode::Overwrite, false).is_err(),
                "expected failure for {bad}"
            );
        }
        assert!(store.0.list().unwrap().is_empty());

        // Export refuses corrupted non-UTF-8 prompt files.
        fs::create_dir_all(store.0.root()).unwrap();
        fs::write(store.0.root().join("broken.md"), [0xff, 0xfe]).unwrap();
        let err = export_bundle(&store.0, None, None, &[]).unwrap_err();
        assert!(err.contains("broken"), "unexpected: {err}");
    }
}

//! Deterministic shell completion script generator for Bash, Zsh, and Fish.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
}

impl Shell {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bash" => Ok(Self::Bash),
            "zsh" => Ok(Self::Zsh),
            "fish" => Ok(Self::Fish),
            other => Err(format!(
                "unsupported shell '{other}' (expected one of: bash, zsh, fish)"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct FlagSpec {
    long: &'static str,
    short: Option<&'static str>,
    takes_value: bool,
    description: &'static str,
    choices: &'static [&'static str],
}

#[derive(Debug, Clone, Copy)]
struct CommandSpec {
    name: &'static str,
    aliases: &'static [&'static str],
    description: &'static str,
    completes_prompt_names: bool,
    positional_choices: &'static [&'static str],
    flags: &'static [FlagSpec],
}

const FLAG_JSON: FlagSpec = FlagSpec {
    long: "--json",
    short: None,
    takes_value: false,
    description: "Emit machine-readable JSON output",
    choices: &[],
};

const FLAG_FORCE: FlagSpec = FlagSpec {
    long: "--force",
    short: Some("-f"),
    takes_value: false,
    description: "Replace an existing destination after backing it up",
    choices: &[],
};

const FLAG_PREFIX: FlagSpec = FlagSpec {
    long: "--prefix",
    short: None,
    takes_value: true,
    description: "Filter by prompt name prefix",
    choices: &[],
};

const FLAG_QUERY: FlagSpec = FlagSpec {
    long: "--query",
    short: None,
    takes_value: true,
    description: "Filter by case-insensitive substring query",
    choices: &[],
};

const FLAG_TAG: FlagSpec = FlagSpec {
    long: "--tag",
    short: Some("-t"),
    takes_value: true,
    description: "Filter or attach a prompt tag",
    choices: &[],
};

const FLAG_LIMIT: FlagSpec = FlagSpec {
    long: "--limit",
    short: None,
    takes_value: true,
    description: "Maximum number of items to return",
    choices: &[],
};

const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "setup",
        aliases: &[],
        description: "Detect, configure, and verify agent clients",
        completes_prompt_names: false,
        positional_choices: &[],
        flags: &[
            FlagSpec {
                long: "--client",
                short: None,
                takes_value: true,
                description: "Target a specific harness (repeatable)",
                choices: &[],
            },
            FlagSpec {
                long: "--dry-run",
                short: None,
                takes_value: false,
                description: "Print a zero-write installation plan",
                choices: &[],
            },
            FLAG_JSON,
            FlagSpec {
                long: "--force",
                short: None,
                takes_value: false,
                description: "Replace conflicting managed entries",
                choices: &[],
            },
        ],
    },
    CommandSpec {
        name: "set",
        aliases: &[],
        description: "Save or replace a prompt",
        completes_prompt_names: true,
        positional_choices: &[],
        flags: &[
            FLAG_TAG,
            FlagSpec {
                long: "--tags",
                short: None,
                takes_value: true,
                description: "Attach comma-separated prompt tags",
                choices: &[],
            },
            FlagSpec {
                long: "--description",
                short: Some("-d"),
                takes_value: true,
                description: "Single-line summary stored in frontmatter",
                choices: &[],
            },
        ],
    },
    CommandSpec {
        name: "get",
        aliases: &["expand"],
        description: "Print an expanded prompt",
        completes_prompt_names: true,
        positional_choices: &[],
        flags: &[],
    },
    CommandSpec {
        name: "render",
        aliases: &[],
        description: "Render a prompt with optional trace and JSON output",
        completes_prompt_names: true,
        positional_choices: &[],
        flags: &[
            FlagSpec {
                long: "--trace",
                short: None,
                takes_value: false,
                description: "Explain include chain, resolved variables, defaults, and stats",
                choices: &[],
            },
            FLAG_JSON,
        ],
    },
    CommandSpec {
        name: "show",
        aliases: &[],
        description: "Print a prompt template, tags, includes, and blanks",
        completes_prompt_names: true,
        positional_choices: &[],
        flags: &[],
    },
    CommandSpec {
        name: "inspect",
        aliases: &[],
        description: "Inspect template variables, defaults, includes, and history",
        completes_prompt_names: true,
        positional_choices: &[],
        flags: &[FLAG_JSON],
    },
    CommandSpec {
        name: "graph",
        aliases: &[],
        description: "Analyze include dependency graph, cycles, and reverse dependents",
        completes_prompt_names: true,
        positional_choices: &[],
        flags: &[FLAG_JSON],
    },
    CommandSpec {
        name: "fmt",
        aliases: &[],
        description: "Canonicalize frontmatter keys, tags, trailing whitespace, and line endings",
        completes_prompt_names: true,
        positional_choices: &[],
        flags: &[
            FlagSpec {
                long: "--check",
                short: None,
                takes_value: false,
                description: "Check formatting without writing files (exit non-zero if changes needed)",
                choices: &[],
            },
            FLAG_JSON,
        ],
    },
    CommandSpec {
        name: "validate",
        aliases: &[],
        description: "Dry-run validate prompt parameters, includes, unused args, and type constraints",
        completes_prompt_names: true,
        positional_choices: &[],
        flags: &[
            FlagSpec {
                long: "--type",
                short: None,
                takes_value: true,
                description: "Declare a KEY=TYPE constraint (repeatable)",
                choices: &[],
            },
            FlagSpec {
                long: "--strict",
                short: None,
                takes_value: false,
                description: "Fail on validation warnings as well as errors",
                choices: &[],
            },
            FLAG_JSON,
        ],
    },
    CommandSpec {
        name: "stats",
        aliases: &[],
        description: "Report offline corpus counts, tag frequencies, include depth, and backup metrics",
        completes_prompt_names: false,
        positional_choices: &[],
        flags: &[FLAG_JSON],
    },
    CommandSpec {
        name: "lint",
        aliases: &[],
        description: "Lint prompts for include, placeholder, tag, and default issues",
        completes_prompt_names: true,
        positional_choices: &[],
        flags: &[
            FlagSpec {
                long: "--strict",
                short: None,
                takes_value: false,
                description: "Fail on lint warnings as well as errors",
                choices: &[],
            },
            FLAG_JSON,
        ],
    },
    CommandSpec {
        name: "search",
        aliases: &[],
        description: "Rank prompts by exact name, prefix, tag, and body matches",
        completes_prompt_names: false,
        positional_choices: &[],
        flags: &[FLAG_TAG, FLAG_LIMIT, FLAG_JSON],
    },
    CommandSpec {
        name: "list",
        aliases: &["ls"],
        description: "List, filter, or paginate saved prompts",
        completes_prompt_names: false,
        positional_choices: &[],
        flags: &[
            FLAG_PREFIX,
            FLAG_QUERY,
            FLAG_TAG,
            FLAG_LIMIT,
            FlagSpec {
                long: "--cursor",
                short: None,
                takes_value: true,
                description: "Pagination cursor from a previous page",
                choices: &[],
            },
            FLAG_JSON,
        ],
    },
    CommandSpec {
        name: "rename",
        aliases: &["mv"],
        description: "Atomically rename a prompt and migrate its history",
        completes_prompt_names: true,
        positional_choices: &[],
        flags: &[FLAG_FORCE, FLAG_JSON],
    },
    CommandSpec {
        name: "copy",
        aliases: &["cp", "clone"],
        description: "Atomically copy a prompt to a new name",
        completes_prompt_names: true,
        positional_choices: &[],
        flags: &[FLAG_FORCE, FLAG_JSON],
    },
    CommandSpec {
        name: "history",
        aliases: &[],
        description: "List saved backup revisions for a prompt",
        completes_prompt_names: true,
        positional_choices: &[],
        flags: &[FLAG_LIMIT, FLAG_JSON],
    },
    CommandSpec {
        name: "diff",
        aliases: &[],
        description: "Diff current prompt against a backup revision",
        completes_prompt_names: true,
        positional_choices: &[],
        flags: &[
            FlagSpec {
                long: "--revision",
                short: Some("-r"),
                takes_value: true,
                description: "Base backup revision ID or version hash",
                choices: &[],
            },
            FlagSpec {
                long: "--against",
                short: None,
                takes_value: true,
                description: "Target backup revision ID or version hash",
                choices: &[],
            },
            FlagSpec {
                long: "--context",
                short: Some("-U"),
                takes_value: true,
                description: "Number of unchanged context lines",
                choices: &[],
            },
            FLAG_JSON,
        ],
    },
    CommandSpec {
        name: "restore",
        aliases: &[],
        description: "Restore a prompt from backup history",
        completes_prompt_names: true,
        positional_choices: &[],
        flags: &[
            FlagSpec {
                long: "--revision",
                short: None,
                takes_value: true,
                description: "Backup revision ID or version hash to restore",
                choices: &[],
            },
            FlagSpec {
                long: "--expected-version",
                short: None,
                takes_value: true,
                description: "Optimistic concurrency version hash",
                choices: &[],
            },
            FLAG_JSON,
        ],
    },
    CommandSpec {
        name: "prune",
        aliases: &[],
        description: "Prune older backup snapshots while preserving recent revisions",
        completes_prompt_names: true,
        positional_choices: &[],
        flags: &[
            FlagSpec {
                long: "--keep",
                short: Some("-k"),
                takes_value: true,
                description: "Number of newest backup snapshots to keep per prompt (minimum 1)",
                choices: &[],
            },
            FlagSpec {
                long: "--dry-run",
                short: None,
                takes_value: false,
                description: "Preview backup snapshots that would be pruned without deleting",
                choices: &[],
            },
            FLAG_JSON,
        ],
    },
    CommandSpec {
        name: "export",
        aliases: &[],
        description: "Export prompts as a JSON bundle",
        completes_prompt_names: false,
        positional_choices: &[],
        flags: &[
            FlagSpec {
                long: "--output",
                short: Some("-o"),
                takes_value: true,
                description: "Write bundle JSON to a file path",
                choices: &[],
            },
            FLAG_PREFIX,
            FLAG_QUERY,
            FLAG_TAG,
        ],
    },
    CommandSpec {
        name: "import",
        aliases: &[],
        description: "Import prompts from a JSON bundle",
        completes_prompt_names: false,
        positional_choices: &[],
        flags: &[
            FlagSpec {
                long: "--input",
                short: Some("-i"),
                takes_value: true,
                description: "Read bundle JSON from a file path",
                choices: &[],
            },
            FlagSpec {
                long: "--on-conflict",
                short: None,
                takes_value: true,
                description: "Conflict handling strategy",
                choices: &["skip", "overwrite", "fail"],
            },
            FlagSpec {
                long: "--dry-run",
                short: None,
                takes_value: false,
                description: "Preview import actions without writing",
                choices: &[],
            },
            FLAG_JSON,
        ],
    },
    CommandSpec {
        name: "doctor",
        aliases: &[],
        description: "Run read-only storage and client diagnostics",
        completes_prompt_names: false,
        positional_choices: &[],
        flags: &[FLAG_JSON],
    },
    CommandSpec {
        name: "completions",
        aliases: &[],
        description: "Generate shell completion scripts",
        completes_prompt_names: false,
        positional_choices: &["bash", "zsh", "fish"],
        flags: &[],
    },
    CommandSpec {
        name: "delete",
        aliases: &["remove", "rm"],
        description: "Delete a prompt",
        completes_prompt_names: true,
        positional_choices: &[],
        flags: &[],
    },
    CommandSpec {
        name: "path",
        aliases: &[],
        description: "Print the prompt directory",
        completes_prompt_names: false,
        positional_choices: &[],
        flags: &[],
    },
    CommandSpec {
        name: "serve",
        aliases: &[],
        description: "Run the stdio MCP server",
        completes_prompt_names: false,
        positional_choices: &[],
        flags: &[],
    },
    CommandSpec {
        name: "help",
        aliases: &[],
        description: "Print usage information",
        completes_prompt_names: false,
        positional_choices: &[],
        flags: &[],
    },
    CommandSpec {
        name: "version",
        aliases: &[],
        description: "Print binary version",
        completes_prompt_names: false,
        positional_choices: &[],
        flags: &[],
    },
];

/// Generates a deterministic completion script for `shell`.
pub fn generate(shell: Shell) -> String {
    match shell {
        Shell::Bash => generate_bash(),
        Shell::Zsh => generate_zsh(),
        Shell::Fish => generate_fish(),
    }
}

fn all_command_names() -> Vec<&'static str> {
    let mut names = Vec::new();
    for cmd in COMMANDS {
        names.push(cmd.name);
        names.extend_from_slice(cmd.aliases);
    }
    names
}

fn command_pattern(cmd: &CommandSpec) -> String {
    let mut parts = Vec::with_capacity(1 + cmd.aliases.len());
    parts.push(cmd.name);
    parts.extend_from_slice(cmd.aliases);
    parts.join("|")
}

fn format_flag_tokens(flags: &[FlagSpec]) -> String {
    let mut tokens = Vec::new();
    for flag in flags {
        tokens.push(flag.long);
        if let Some(short) = flag.short {
            tokens.push(short);
        }
    }
    tokens.join(" ")
}

fn generate_bash() -> String {
    let subcommands = all_command_names().join(" ");
    let mut out = String::new();
    out.push_str("# Bash completion for expander-mcp\n");
    out.push_str("# Generated deterministically by: expander-mcp completions bash\n\n");
    out.push_str("_expander_mcp_prompt_names() {\n");
    out.push_str("    expander-mcp list 2>/dev/null | awk '{print $1}'\n");
    out.push_str("}\n\n");
    out.push_str("_expander_mcp_completions() {\n");
    out.push_str("    local cur prev cmd\n");
    out.push_str("    cur=\"${COMP_WORDS[COMP_CWORD]}\"\n");
    out.push_str("    prev=\"${COMP_WORDS[COMP_CWORD-1]}\"\n");
    out.push_str("    cmd=\"${COMP_WORDS[1]}\"\n\n");
    out.push_str("    if [[ ${COMP_CWORD} -eq 1 ]]; then\n");
    out.push_str(&format!(
        "        COMPREPLY=( $(compgen -W \"{subcommands}\" -- \"${{cur}}\") )\n"
    ));
    out.push_str("        return 0\n");
    out.push_str("    fi\n\n");
    out.push_str("    case \"${cmd}\" in\n");

    for cmd in COMMANDS {
        let pattern = command_pattern(cmd);
        let flag_words = format_flag_tokens(cmd.flags);
        out.push_str(&format!("        {pattern})\n"));

        let choice_flags: Vec<&FlagSpec> = cmd
            .flags
            .iter()
            .filter(|flag| !flag.choices.is_empty())
            .collect();
        if !choice_flags.is_empty() {
            out.push_str("            case \"${prev}\" in\n");
            for flag in choice_flags {
                let choices = flag.choices.join(" ");
                out.push_str(&format!("                {})\n", flag.long));
                out.push_str(&format!(
                    "                    COMPREPLY=( $(compgen -W \"{choices}\" -- \"${{cur}}\") )\n"
                ));
                out.push_str("                    return 0\n");
                out.push_str("                    ;;\n");
            }
            out.push_str("            esac\n");
        }

        if !cmd.positional_choices.is_empty() {
            let choices = cmd.positional_choices.join(" ");
            out.push_str(&format!(
                "            COMPREPLY=( $(compgen -W \"{choices}\" -- \"${{cur}}\") )\n"
            ));
        } else if cmd.completes_prompt_names && !flag_words.is_empty() {
            out.push_str("            if [[ \"${cur}\" == -* ]]; then\n");
            out.push_str(&format!(
                "                COMPREPLY=( $(compgen -W \"{flag_words}\" -- \"${{cur}}\") )\n"
            ));
            out.push_str("            else\n");
            out.push_str(
                "                COMPREPLY=( $(compgen -W \"$(_expander_mcp_prompt_names)\" -- \"${cur}\") )\n",
            );
            out.push_str("            fi\n");
        } else if cmd.completes_prompt_names {
            out.push_str(
                "            COMPREPLY=( $(compgen -W \"$(_expander_mcp_prompt_names)\" -- \"${cur}\") )\n",
            );
        } else if !flag_words.is_empty() {
            out.push_str(&format!(
                "            COMPREPLY=( $(compgen -W \"{flag_words}\" -- \"${{cur}}\") )\n"
            ));
        } else {
            out.push_str("            COMPREPLY=()\n");
        }
        out.push_str("            return 0\n");
        out.push_str("            ;;\n");
    }

    out.push_str("    esac\n");
    out.push_str("}\n\n");
    out.push_str("complete -F _expander_mcp_completions expander-mcp\n");
    out
}

fn generate_zsh() -> String {
    let mut out = String::new();
    out.push_str("#compdef expander-mcp\n");
    out.push_str("# Zsh completion for expander-mcp\n");
    out.push_str("# Generated deterministically by: expander-mcp completions zsh\n\n");
    out.push_str("_expander_mcp_prompt_names() {\n");
    out.push_str("    local -a prompts\n");
    out.push_str("    prompts=(${(f)\"$(expander-mcp list 2>/dev/null | awk '{print $1}')\"})\n");
    out.push_str("    _describe -t prompts 'saved prompts' prompts\n");
    out.push_str("}\n\n");
    out.push_str("_expander_mcp() {\n");
    out.push_str("    local -a commands\n");
    out.push_str("    commands=(\n");
    for cmd in COMMANDS {
        out.push_str(&format!("        '{}:{}'\n", cmd.name, cmd.description));
        for alias in cmd.aliases {
            out.push_str(&format!("        '{alias}:{}'\n", cmd.description));
        }
    }
    out.push_str("    )\n\n");
    out.push_str("    _arguments -C \\\n");
    out.push_str("        '1:command:->command' \\\n");
    out.push_str("        '*::arg:->args'\n\n");
    out.push_str("    case $state in\n");
    out.push_str("        command)\n");
    out.push_str("            _describe -t commands 'expander-mcp commands' commands\n");
    out.push_str("            ;;\n");
    out.push_str("        args)\n");
    out.push_str("            case $words[1] in\n");

    for cmd in COMMANDS {
        let pattern = command_pattern(cmd);
        out.push_str(&format!("                {pattern})\n"));
        out.push_str("                    _arguments \\\n");
        for flag in cmd.flags {
            let opt_spec = match flag.short {
                Some(short) => format!("'({short} {})'{{{short},{}}}", flag.long, flag.long),
                None => format!("'{}'", flag.long),
            };
            let suffix = if !flag.choices.is_empty() {
                format!(":value:({})", flag.choices.join(" "))
            } else if flag.takes_value {
                ":value:".to_string()
            } else {
                String::new()
            };
            // Combine flag spec cleanly in zsh `_arguments` syntax.
            if flag.short.is_some() {
                out.push_str(&format!(
                    "                        {opt_spec}'[{}]{suffix}' \\\n",
                    flag.description
                ));
            } else {
                out.push_str(&format!(
                    "                        '{}[{}]{suffix}' \\\n",
                    flag.long, flag.description
                ));
            }
        }
        if !cmd.positional_choices.is_empty() {
            out.push_str(&format!(
                "                        '1:shell:({})'\n",
                cmd.positional_choices.join(" ")
            ));
        } else if cmd.completes_prompt_names {
            out.push_str("                        '*:prompt:_expander_mcp_prompt_names'\n");
        } else {
            out.push_str("                        '*:file:_files'\n");
        }
        out.push_str("                    ;;\n");
    }

    out.push_str("            esac\n");
    out.push_str("            ;;\n");
    out.push_str("    esac\n");
    out.push_str("}\n\n");
    out.push_str("compdef _expander_mcp expander-mcp\n");
    out
}

fn generate_fish() -> String {
    let mut out = String::new();
    out.push_str("# Fish completion for expander-mcp\n");
    out.push_str("# Generated deterministically by: expander-mcp completions fish\n\n");
    out.push_str("function __expander_mcp_prompt_names\n");
    out.push_str("    expander-mcp list 2>/dev/null | awk '{print $1}'\n");
    out.push_str("end\n\n");
    out.push_str("complete -c expander-mcp -f\n");

    for cmd in COMMANDS {
        out.push_str(&format!(
            "complete -c expander-mcp -n '__fish_use_subcommand' -a '{}' -d '{}'\n",
            cmd.name, cmd.description
        ));
        for alias in cmd.aliases {
            out.push_str(&format!(
                "complete -c expander-mcp -n '__fish_use_subcommand' -a '{alias}' -d '{}'\n",
                cmd.description
            ));
        }
    }
    out.push('\n');

    for cmd in COMMANDS {
        let mut names = Vec::with_capacity(1 + cmd.aliases.len());
        names.push(cmd.name);
        names.extend_from_slice(cmd.aliases);
        let cond = format!("__fish_seen_subcommand_from {}", names.join(" "));

        if cmd.completes_prompt_names {
            out.push_str(&format!(
                "complete -c expander-mcp -n '{cond}' -a '(__expander_mcp_prompt_names)'\n"
            ));
        }
        if !cmd.positional_choices.is_empty() {
            out.push_str(&format!(
                "complete -c expander-mcp -n '{cond}' -a '{}'\n",
                cmd.positional_choices.join(" ")
            ));
        }
        for flag in cmd.flags {
            let long_name = flag.long.trim_start_matches('-');
            let short_part = match flag.short {
                Some(short) => format!(" -s {}", short.trim_start_matches('-')),
                None => String::new(),
            };
            let req_part = if flag.takes_value { " -r" } else { "" };
            let choices_part = if !flag.choices.is_empty() {
                format!(" -a '{}'", flag.choices.join(" "))
            } else {
                String::new()
            };
            out.push_str(&format!(
                "complete -c expander-mcp -n '{cond}' -l {long_name}{short_part}{req_part}{choices_part} -d '{}'\n",
                flag.description
            ));
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_shells_and_rejects_unknown_values() {
        assert_eq!(Shell::parse("bash").unwrap(), Shell::Bash);
        assert_eq!(Shell::parse("ZSH").unwrap(), Shell::Zsh);
        assert_eq!(Shell::parse(" fish ").unwrap(), Shell::Fish);

        for bad in ["", "powershell", "nu", "sh", "tcsh"] {
            assert!(
                Shell::parse(bad).is_err(),
                "expected shell '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn generates_deterministic_lf_scripts_covering_all_commands_and_flags() {
        for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
            let first = generate(shell);
            let second = generate(shell);
            assert_eq!(first, second, "non-deterministic output for {shell:?}");
            assert!(!first.is_empty());
            assert!(first.ends_with('\n'));
            assert!(!first.contains('\r'));
            assert!(!first.contains('\u{2014}'));

            for cmd in COMMANDS {
                assert!(
                    first.contains(cmd.name),
                    "missing command '{}' in {shell:?} completions",
                    cmd.name
                );
                for alias in cmd.aliases {
                    assert!(
                        first.contains(alias),
                        "missing alias '{alias}' in {shell:?} completions"
                    );
                }
                for flag in cmd.flags {
                    let expected = match shell {
                        Shell::Fish => flag.long.trim_start_matches('-'),
                        Shell::Bash | Shell::Zsh => flag.long,
                    };
                    assert!(
                        first.contains(expected),
                        "missing flag '{}' in {shell:?} completions",
                        flag.long
                    );
                }
            }

            // Verify key enum completions are present in every shell.
            for choice in ["bash", "zsh", "fish", "skip", "overwrite", "fail"] {
                assert!(
                    first.contains(choice),
                    "missing choice '{choice}' in {shell:?} completions"
                );
            }
        }
    }

    #[test]
    fn generated_scripts_follow_shell_specific_registration_conventions() {
        let bash = generate(Shell::Bash);
        assert!(bash.contains("_expander_mcp_prompt_names()"));
        assert!(bash.contains("_expander_mcp_completions()"));
        assert!(bash.contains("complete -F _expander_mcp_completions expander-mcp"));

        let zsh = generate(Shell::Zsh);
        assert!(zsh.starts_with("#compdef expander-mcp\n"));
        assert!(zsh.contains("_expander_mcp_prompt_names()"));
        assert!(zsh.contains("compdef _expander_mcp expander-mcp"));

        let fish = generate(Shell::Fish);
        assert!(fish.contains("function __expander_mcp_prompt_names"));
        assert!(fish.contains("complete -c expander-mcp -f"));
        assert!(fish.contains("__fish_use_subcommand"));
        assert!(fish.contains("__fish_seen_subcommand_from"));
    }
}

# Expander MCP

![Expander: save a prompt once and run it in any MCP agent with /xp](docs/assets/social-preview.png)

Save a long prompt once. Run it in any MCP-capable agent with a tiny command.

```text
/xp set review-prompt Review the current changes for correctness, regressions,
security issues, and missing tests. Cite exact files and lines.

/xp review-prompt
```

Expander stores prompts locally as Markdown, retrieves them through MCP, and tells the agent to follow the expanded prompt as the current instruction. It is a small native binary: no daemon, database, runtime, account, cloud sync, or telemetry.

## Install

Linux and macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/JagritGumber/expander-mcp/main/install.sh | sh
```

Windows PowerShell:

```powershell
irm https://raw.githubusercontent.com/JagritGumber/expander-mcp/main/install.ps1 | iex
```

The installer downloads a checksum-verified native binary and runs `expander-mcp setup`. Setup detects supported harnesses, registers the MCP server through their native interface, installs the portable `xp` skill, and inspects the resulting registrations. Restart agent sessions that were already open.

You can rerun setup at any time:

```sh
expander-mcp setup
```

Target a particular harness, preview every action without writing, or consume structured results:

```sh
expander-mcp setup --client pi
expander-mcp setup --dry-run
expander-mcp setup --dry-run --json
```

Built-in adapters cover Codex, Claude Code, Pi, Gemini CLI, OpenCode, and Cursor. An explicitly requested missing or unverifiable client is an error instead of a silent skip. Other CLIs that follow the common `mcp add/list/remove` shape can be targeted by executable name:

```sh
expander-mcp setup --client my-agent
```

MCP standardizes how the agent and server communicate; each harness still owns its installation command. When a harness uses a different CLI shape, use its equivalent of `mcp add expander -- expander-mcp serve` or add the generic stdio configuration shown below.

## Install the `xp` skill into other harnesses

Expander is also a standard Agent Skill, so [skills.sh](https://skills.sh) can install the interaction layer into its supported coding agents:

```sh
npx skills add JagritGumber/expander-mcp --skill xp --global
```

This interactively detects and selects installed harnesses. MCP and Agent Skills solve different layers: the skill teaches the agent what `xp` means, while the MCP registration provides the fifteen local tools.

## Use

| Intent | Skill-aware harness | Codex |
|---|---|---|
| Save | `/xp set review-prompt <prompt>` | `$xp set review-prompt <prompt>` |
| Run | `/xp review-prompt` | `$xp review-prompt` |
| Show blanks | `/xp show review-prompt` | `$xp show review-prompt` |
| Edit | `/xp edit review-prompt <change>` | `$xp edit review-prompt <change>` |
| List or search | `/xp list [query]` | `$xp list [query]` |
| History | `/xp history review-prompt` | `$xp history review-prompt` |
| Restore | `/xp restore review-prompt [revision]` | `$xp restore review-prompt [revision]` |
| Delete | `/xp delete review-prompt` | `$xp delete review-prompt` |

Invocation syntax is owned by each harness, not MCP. Codex uses the modern `$xp` skill syntax and retains `/prompts:xp` as a compatibility adapter; Claude Code exposes the skill as `/xp`.

### Arguments and templates

Saved prompts can mix positional and named placeholders in a single pass:

- `$ARGUMENTS` or `{{args}}`: all invocation arguments
- `$1` through `$9`: whitespace-separated positional arguments (multi-digit tokens such as `$100` stay untouched)
- `{{name}}`: a named variable substituted when `name=value` is passed (or filled by a matching `{{name|default}}` elsewhere in the prompt)
- `{{name|default}}`: a named variable with a literal pipe default (works for any ASCII identifier such as `{{env|staging}}` or `{{url|http://localhost:8080}}`, and can contain `:`, `=`, or additional `|`)
- `{{NAME}}`: a required UPPER_SNAKE_CASE blank, filled by a `NAME=value` argument
- `{{NAME?}}`: an optional UPPER_SNAKE_CASE blank
- `{{NAME=default}}`: an UPPER_SNAKE_CASE blank with a default, optionally followed by `: hint`
- `{{> prompt_name}}`: includes another saved prompt's body (with its frontmatter stripped) before placeholder expansion

Add `: hint` to UPPER_SNAKE_CASE blanks to explain what belongs there (for `=` defaults, defaults are literal text and cannot contain `:`). Wrap `name=value` values containing spaces in quotes (for example `FILE="src/my file.rs"` or `focus='error handling'`).

Escape any template token with a leading backslash to emit it literally: `\{{name|default}}`, `\{{FILE}}`, `\{{args}}`, `\{{> prompt_name}}`, `\$1`, and `\$ARGUMENTS` are not expanded or treated as placeholders. An even run of backslashes (such as `\\{{env|staging}}`, `\\{{> shared}}`, or `\\$1`) emits literal backslashes and still expands the token; backslashes not before a template token stay untouched. Other double-brace text, such as `{{ title }}`, `{{color: "red"}}`, or an unsupplied lowercase `{{name}}` without a pipe default, stays untouched so code and template examples remain safe.

### Prompt composition (includes)

Compose reusable fragments by embedding `{{> prompt_name}}` inside any saved prompt:

```sh
expander-mcp set shared-rules "Cite exact files and lines for {{FOCUS=security}}."
expander-mcp set review "Review {{FILE}}.\n{{> shared-rules}}"
expander-mcp get review FILE=src/auth.rs
```

Includes are resolved recursively with frontmatter stripped before variable expansion, so placeholders and defaults work across composed prompts while user-supplied argument values are never re-expanded as includes. Repeated and diamond includes are supported, cycles fail deterministically with the full cycle chain, and recursion is bounded to 8 nested levels (1 MiB expanded size cap).

```text
/xp set focused-review Review {{FILE: the file or diff to review}} for {{focus|security}} at {{env|staging}}. {{NOTES?}}
/xp focused-review FILE=src/auth.rs focus=performance env=production
/xp focused-review
```

You can leave blanks empty. `expand_prompt` lists them under `unresolved` and keeps them in the text as written. The agent fills each required blank from the conversation, such as the file you just edited or the current diff. It says which value it used in one line, then carries on. It asks only when the context doesn't make the value clear. It fills optional blanks only when the answer is obvious.

`/xp show <name>` prints a prompt's template, tags, blanks, positional forms, and any template validation warnings (such as conflicting defaults or reserved `args` modifiers). `/xp edit <name> <change>` rewrites a saved prompt in place, keeping the blanks the change doesn't mention. An edit is refused if the prompt changed after the agent read it. Every replace or delete keeps the latest previous text as `.<name>.md.bak` and appends a versioned snapshot under `.history/<name>/`, so `/xp history <name>`, `expander-mcp diff <name>`, and `/xp restore <name> [revision]` can inspect, compare, and roll back earlier revisions safely.

### Tags and metadata

Prompts can carry optional YAML-style frontmatter for `tags` and a single-line `description`:

```markdown
---
description: Strict Rust security checklist
tags: [rust, security]
---
Review {{FILE}} for memory safety and injection bugs.
```

Existing plain `.md` prompt files require no migration and keep working as before. Frontmatter is stripped automatically during expansion (`get`, `expand_prompt`, and `prompts/get`), while tags are normalized to lowercase, sorted, and deduplicated deterministically.

## Terminal CLI

The same library is available without an agent:

```sh
expander-mcp set review-prompt --tag rust --tag security "Review this change carefully."
expander-mcp list
expander-mcp search security --tag rust --json
expander-mcp get review-prompt
expander-mcp render review-prompt --trace --json
expander-mcp show review-prompt
expander-mcp inspect review-prompt --json
expander-mcp graph --json
expander-mcp fmt --check
expander-mcp validate review-prompt FILE=src/auth.rs --strict
expander-mcp stats --json
expander-mcp lint --strict --json
expander-mcp rename review-prompt rust-review
expander-mcp copy rust-review rust-review-template
expander-mcp history rust-review
expander-mcp diff rust-review
expander-mcp restore rust-review
expander-mcp prune --keep 5 --dry-run
expander-mcp doctor
expander-mcp completions bash
expander-mcp delete rust-review-template
expander-mcp path
```

Filter by prefix, tags (repeatable with AND matching), or substring query and paginate deterministically:

```sh
expander-mcp list --tag rust --tag security --json
expander-mcp list --prefix code- --query security --limit 20 --json
expander-mcp list --prefix code- --limit 20 --cursor after:code-20 --json
```

Inspect template structure (positional argument count, named variables, defaults, tags, direct and missing includes, backup history count, and template warnings):

```sh
expander-mcp inspect review-prompt
expander-mcp inspect review-prompt --json
```

Analyze include dependencies across the entire library or focused on one prompt (edges, dependency-first topological order, direct and transitive reverse dependents, canonical cycle paths, missing targets, and unreferenced prompts):

```sh
expander-mcp graph
expander-mcp graph shared-rules --json
```

Canonicalize prompt files deterministically (sorting and deduplicating frontmatter keys and tags, normalizing line endings to LF, and stripping trailing line whitespace while preserving body semantics; pass `--check` in CI for zero-write verification):

```sh
expander-mcp fmt --check
expander-mcp fmt --check --json
expander-mcp fmt
```

Dry-run validate a prompt's includes, required named and positional parameters, unused extra arguments, empty values, and type constraints (`string`, `non_empty`, `int`, `uint`, `positive_int`, `float`, `bool`, `json`, `url`, `enum(a,b)` via placeholder hints or repeatable `--type KEY=TYPE`):

```sh
expander-mcp validate review-prompt FILE=src/auth.rs
expander-mcp validate deploy SERVICE=api RETRIES=3 --type SERVICE=enum(api,worker) --strict --json
```

Compute deterministic offline corpus statistics (prompt counts, sorted tag frequencies, max include depth, named and positional parameter counts, and `.history`/`.bak` backup storage metrics without creating or mutating files):

```sh
expander-mcp stats
expander-mcp stats --json
```

Lint a single prompt or the entire library statically for dangling includes, include cycles, malformed placeholders, duplicate or empty frontmatter tags, and unused default overrides (pass `--strict` to exit non-zero on warnings too):

```sh
expander-mcp lint
expander-mcp lint review-prompt --strict --json
```

Render a prompt with deterministic trace/explain output showing the expanded include chain, resolved named and positional variables, defaults used, unresolved blanks, and output line/char/byte statistics:

```sh
expander-mcp render review-prompt --trace FILE=src/auth.rs
expander-mcp render review-prompt --trace --json FILE=src/auth.rs
```

Run deterministic ranked search scoring exact name, prefix, tag, description, and body matches with UTF-8-safe snippet extraction and lexicographical tie-breaking:

```sh
expander-mcp search security
expander-mcp search "memory safety" --tag rust --limit 5 --json
```

Rename or copy prompts atomically with collision and symlink guards (pass `--force` to replace an existing destination after backing it up; `rename` also migrates backup history):

```sh
expander-mcp rename old-name new-name
expander-mcp rename old-name existing-name --force --json
expander-mcp copy base-prompt cloned-prompt
expander-mcp copy base-prompt existing-name --force --json
```

Generate deterministic shell completions for Bash, Zsh, or Fish:

```sh
expander-mcp completions bash > ~/.local/share/bash-completion/completions/expander-mcp
expander-mcp completions zsh > ~/.zfunc/_expander-mcp
expander-mcp completions fish > ~/.config/fish/completions/expander-mcp.fish
```

Inspect backup revisions, diff current text against any saved revision (or between two revisions), restore with optimistic locking, and prune older backup snapshots safely while preserving active prompts and a minimum retention bound (`--keep >= 1`):

```sh
expander-mcp history review-prompt --limit 10 --json
expander-mcp diff review-prompt
expander-mcp diff review-prompt 000001-0123456789abcdef --context 2
expander-mcp diff review-prompt --revision 000001-0123456789abcdef --against 000002-fedcba9876543210 --json
expander-mcp restore review-prompt --revision 000001-0123456789abcdef --expected-version <current-version>
expander-mcp prune --keep 5 --dry-run --json
expander-mcp prune review-prompt --keep 5 --json
```

Export and import portable JSON prompt bundles (with `--tag` filtering, `--dry-run` previews, and `--on-conflict skip|overwrite|fail`, defaulting to `fail`):

```sh
expander-mcp export --output prompts-bundle.json
expander-mcp export --prefix code- --tag rust --query security > code-prompts.json
expander-mcp import prompts-bundle.json --dry-run --on-conflict skip
expander-mcp import prompts-bundle.json --on-conflict overwrite --json
```

Run read-only diagnostics to check prompt storage health, corrupt or non-UTF-8 prompt and backup files, symlink safety, template warnings, and detected MCP client config validity (Cursor, Claude Code, Gemini CLI, OpenCode, Codex, and `xp` skill adapters):

```sh
expander-mcp doctor
expander-mcp doctor --json
```

`expander-mcp doctor` never creates or modifies files and exits non-zero if any error is found.

Pipe multiline prompts into `set`:

```sh
expander-mcp set review-prompt < review-prompt.md
```

Prompts live in `$XDG_DATA_HOME/expander-mcp/prompts` or `~/.local/share/expander-mcp/prompts`. Set `EXPANDER_MCP_DIR` to use another directory or a synced folder.

## MCP tools

- `set_prompt(name, prompt, tags?, description?, expected_version?)`: saves a prompt with optional frontmatter metadata; fails if `expected_version` no longer matches
- `expand_prompt(name, arguments?)`: resolves `{{> prompt_name}}` includes, strips frontmatter, expands placeholders in a single pass, and returns `prompt` plus any `unresolved` blanks
- `get_prompt(name)`: returns the template body, `tags`, optional `description`, `includes` (when present), `placeholders`, `positional` forms, `version`, and any template `warnings`
- `prompt_inspect(name)`: inspects a prompt and returns `positional_arg_count`, `uses_all_arguments`, `positional`, `named_variables`, `defaults`, `tags`, `includes`, `missing_includes`, optional `include_error`, `backup_history_count`, and `warnings`
- `prompt_graph(name?)`: analyzes include dependencies across one prompt or the entire library, returning `nodes`, `edges`, `missing_targets`, `reverse_dependents`, optional `transitive_dependents`, `topological_order`, `has_cycles`, `cycles`, and `unreferenced`
- `prompt_validate(name, arguments?, values?, types?, strict?)`: dry-run validates a prompt's includes, required named and positional parameters, unused extra arguments, and type or empty value constraints without modifying storage
- `prompt_lint(name?)`: statically lints one prompt or the entire library for dangling includes, include cycles, malformed placeholders, duplicate or empty tags, and unused default overrides
- `prompt_search(query, tag?, tags?, limit?)`: performs deterministic ranked search scoring exact name, prefix, tag, description, and body matches with snippet extraction and lexicographical tie-breaking
- `list_prompts(prefix?, query?, tag?, tags?, cursor?, limit?)`: returns filtered, sorted `prompts` (with `tags` when present), `total`, and `nextCursor` when more pages exist
- `rename_prompt(from, to, overwrite?)`: atomically renames a prompt and migrates its backup history, refusing collisions unless `overwrite` is true
- `copy_prompt(from, to, overwrite?)`: atomically copies a prompt with its frontmatter metadata, refusing collisions unless `overwrite` is true
- `prompt_history(name, limit?)`: returns `current_version` and backup `revisions` ordered newest first
- `prompt_diff(name, revision?, against?, context?)`: compares a saved backup revision against the current prompt (or another revision), returning a unified diff and line change stats
- `prompt_restore(name, revision?, expected_version?)`: restores the latest backup or a specific revision ID or version hash, failing if `expected_version` no longer matches
- `delete_prompt(name)`: deletes a prompt after saving a backup snapshot

The server also implements MCP `prompts/list` and `prompts/get`, so clients with native prompt browsing can discover saved prompts directly. `prompts/list` supports `cursor`, `limit`, `prefix`, `query`, `tag`, and `tags` parameters, includes `tags` on tagged prompts, and emits `nextCursor` when additional pages remain. Each named blank or pipe-default parameter appears as its own prompt argument, after the positional `arguments` entry when the prompt uses `$1`-style forms. None is marked required, so a field you leave empty is passed to the agent to fill in, and a value written as `NAME=value` goes to that blank whichever field it is in.

### Manual client configuration

```sh
codex mcp add expander -- expander-mcp serve
claude mcp add --scope user expander -- expander-mcp serve
pi mcp add expander -- expander-mcp serve
gemini mcp add --scope user expander expander-mcp serve
opencode mcp add expander --global -- expander-mcp serve
```

Generic stdio configuration:

```json
{
  "mcpServers": {
    "expander": {
      "command": "expander-mcp",
      "args": ["serve"]
    }
  }
}
```

## Build and development

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo build --release --locked
```

Requires Rust 1.85 or newer (Rust 2024 edition). The server uses newline-delimited JSON-RPC 2.0 over stdio and has only `serde` and `serde_json` as dependencies.

To test CLI or MCP commands against an isolated prompt directory without touching your personal prompts:

```sh
EXPANDER_MCP_DIR=/tmp/expander-dev cargo run -- set demo "Review {{FILE}} for {{FOCUS=security}}."
EXPANDER_MCP_DIR=/tmp/expander-dev cargo run -- expand demo FILE="src/main.rs"
```

## Privacy and safety

- Prompts never leave your computer through Expander.
- Expander does not execute prompt text; the connected agent decides how to act on it under that agent's normal permissions.
- Prompt names are restricted to safe cross-platform filename characters, and prompt and backup writes are atomic and refuse symbolic links.
- Deletion is a separate MCP tool and the installed adapters require explicit intent.

## License

MIT

use std::path::Path;

/// Supported platforms for skill installation.
const PLATFORMS: &[(&str, &str)] = &[
    ("claude", ".claude/commands/kodex.md"),
    ("cursor", ".cursor/rules/kodex.md"),
    ("vscode", ".github/copilot-instructions.md"),
    ("codex", ".codex/skills/kodex.md"),
    ("opencode", ".config/opencode/skills/kodex.md"),
    ("aider", ".aider/skills/kodex.md"),
    ("kiro", ".kiro/steering/kodex.md"),
];

const CLAUDE_DIRECTIVE: &str = r#"# kodex
At session start, call the kodex `knowledge_context` MCP tool to load knowledge from previous sessions. Use `recall_for_task` when working on specific tasks.
When querying kodex, use specific code identifiers (function/class/module names) not natural language descriptions. Translate user questions into concrete keywords before calling query_graph or recall.
When you discover a pattern, fix a bug, or make a design decision, automatically call `learn` without asking. Use appropriate types: bug_pattern, convention, decision, architecture, coupling, lesson, tech_debt.
"#;

const SKILL_CONTENT: &str = r#"# kodex

AI knowledge graph with persistent memory.

## Usage
At session start, call `knowledge_context` to load knowledge from previous sessions. Use `recall_for_task` for task-relevant knowledge.
When querying kodex, use specific code identifiers (function/class/module names) not natural language descriptions. Translate user questions into concrete keywords before calling query_graph or recall.
When you discover a pattern, fix a bug, or make a design decision, automatically call `learn` without asking. Use appropriate types: bug_pattern, convention, decision, architecture, coupling, lesson, tech_debt.
When calling `learn`, **always pass `related_nodes`** with the node UUIDs that the knowledge applies to (resolve via `get_node`). Without `related_nodes`, the entry is invisible to `recall_for_task`'s 30-point `node_overlap` scoring and shows up only via fuzzy keyword/file matching. Also pass `applies_when` (e.g. "auth modification", "DB migration") so future retrieval can match by intent, not just identifiers.

## MCP Tools (auto-available via `kodex serve`)

### Knowledge lifecycle
- `learn` — save/reinforce a pattern/decision/convention (returns UUID)
- `recall` — search knowledge by keyword or type
- `recall_for_task` — ranked retrieval: question + touched_files + node_uuids → top-N
- `get_task_context` — full briefing for current task (question + files → ranked knowledge + stale warnings)
- `knowledge_context` — read all knowledge at session start
- `update_knowledge` — update status/scope/applies_when on existing entry
- `forget` — remove knowledge by title/type/confidence

### Knowledge linking
- `link_knowledge_to_nodes` — connect knowledge UUID to node UUIDs
- `clear_knowledge_links` — remove all links for a knowledge entry
- `save_insight` — link nodes with a named pattern
- `add_edge` — add relationship between code nodes

### Graph
- `query_graph` — BFS/DFS search over code graph
- `get_node` — node details by label
- `god_nodes` — most-connected entities

### Maintenance
- `detect_stale` — find knowledge linked to deleted/changed nodes

## CLI

- `kodex run .` — build knowledge graph
- `kodex query "how does auth work"` — search graph
- `kodex explain "ClassName"` — show node details
- `kodex update .` — re-extract code (AST only)
- `kodex import` — import Claude Code memories into kodex
- `kodex export` — export kodex knowledge to Claude Code memories
"#;

const ARCHAEOLOGY_SKILL_CONTENT: &str = r#"---
description: Git archaeology — iterate every commit, extract bug patterns and decisions, store in Kodex knowledge graph
argument-hint: '[--repo <path>] [--range <git-range>] [--crate <name>] [--waves N]'
allowed-tools: Bash, Agent, Read, Write, Glob, Grep
---

# Git Archaeology Pipeline

Iterate through a git repository's commit history, extract bug patterns and design decisions, and store them in Kodex via `learn`. Each sub-agent analyzes a batch of commits end-to-end: pre-filters obvious noise, fetches diffs for the rest, and stores findings directly.

## Architecture

```
git log (all commits)
    ↓ split into batches of 20
    ↓ spawn --waves agents concurrently per wave
    each agent:
        pre-filter obvious docs/meta (no diff fetch)
        git show → full diff for the rest
        analyze → store via mcp__kodex__learn
        write extracted/<sha>.json or extracted/<sha>.skip
    ↓ summary
```

---

## Step 0: Parse Arguments and Setup

Parse `$ARGUMENTS`:
- `--repo <path>` → repo to analyze (default: `pwd`)
- `--range <git-range>` → revision range (default: all reachable commits)
- `--crate <name>` → Rust crate name for applicability context (default: read from `Cargo.toml`)
- `--waves N` → max parallel agents per wave (default: `6`, max: `10`)

```bash
REPO=<resolved absolute path>
WORKDIR="$REPO/.kodex-archaeology"
mkdir -p "$WORKDIR/extracted"
grep -qxF '.kodex-archaeology/' "$REPO/.gitignore" 2>/dev/null \
  || echo '.kodex-archaeology/' >> "$REPO/.gitignore"
```

Read crate name: `grep '^name' "$REPO/Cargo.toml" | head -1 | cut -d'"' -f2` (fallback: "unknown").

Extract all commit metadata (no diffs):

```bash
git -C "$REPO" log <range> --no-merges \
  --format="COMMIT %H|%ad|%an|%s" --date=short \
  --name-only --diff-filter=ACDMRT
```

Parse into records: `sha|date|author|subject|file1,file2,...`

**Resume filter:** remove any SHA that already has `$WORKDIR/extracted/<sha>.json` or `$WORKDIR/extracted/<sha>.skip`.

Report: total commits, already processed, remaining.

---

## Step 1: Process in Waves

Split remaining commits into **batches of 20**. Spawn `--waves` agents concurrently. Wait for each wave to complete before starting the next.

**Sub-agent prompt (substitute REPO_PATH, WORKDIR_PATH, CRATE_NAME, BATCH at runtime):**

---
```
You are analyzing a batch of git commits for a knowledge archaeology pipeline.
Repo: REPO_PATH
Working dir (absolute): WORKDIR_PATH
Rust crate context: CRATE_NAME

For each commit, follow this two-step process:

━━━ STEP 1: PRE-FILTER (no diff needed) ━━━

Given only the subject and changed file list, decide: SKIP or ANALYZE.

SKIP immediately if the commit is purely:
- docs, typo, whitespace, fmt, clippy, rustfmt, README, CHANGELOG
- version bump, dep update, CI, build script
- test-only, bench-only, example-only
AND the changed files are exclusively in:
  tests/, docs/, benches/, examples/, .github/, *.md,
  Cargo.toml, Cargo.lock, build.rs, Makefile

For SKIP: write an empty file WORKDIR_PATH/extracted/<sha>.skip and move to the next commit.

When uncertain → ANALYZE.

━━━ STEP 2: ANALYZE (fetch full diff) ━━━

For each commit that survived pre-filter, run:

  git -C REPO_PATH show --no-color --unified=3 <sha> 2>/dev/null | head -500

Analyze the diff and determine:
- Is there a real bug fix, design decision, or non-obvious pattern here?
- If yes: extract structured knowledge and store it.
- If no (pure refactor, cosmetic, false alarm): write WORKDIR_PATH/extracted/<sha>.skip and continue.

━━━ STEP 3: STORE findings ━━━

For commits with actionable knowledge, call mcp__kodex__learn with:

  type:
    "bug_pattern"  — race, leak, bounds, crash, timeout, wire-protocol issues
    "decision"     — design choices, protocol decisions, API trade-offs
    "lesson"       — process or architectural lessons
    "architecture" — structural/system design findings

  title: ≤80 chars describing the bug CLASS or decision (not the specific fix)

  description:
    **Category:** <race|leak|wire-protocol|bounds|timeout|lifecycle|flow-control|type-system|network-routing|performance|design|other>
    **Severity:** <high|medium|low>  |  **Verdict:** <applies|partial|eliminated|uncertain>
    **Repo:** REPO_PATH  |  **SHA:** <short_sha> (<date>)
    **Subject:** <original subject>

    ### Root Cause
    <2-4 sentences: what was fundamentally wrong or decided>

    ### Rust Applicability
    <2-4 sentences: can this pattern exist in Rust? what triggers it?>

    ### Audit Targets
    - CRATE_NAME/<file>::<function>  (or "unknown" if unclear)

  tags: [<3-6 keywords>, <category>, <rust_verdict>, "CRATE_NAME", "archaeology"]

rust_verdict meanings:
  "applies"    — same bug/pattern can exist in Rust as written
  "partial"    — Rust eliminates some aspects but core risk remains
  "eliminated" — Rust type system structurally prevents this bug class (do NOT store — not actionable)
  "uncertain"  — need to inspect actual Rust source

After storing, write WORKDIR_PATH/extracted/<sha>.json:
  {"sha":"<full>","short_sha":"<7>","title":"<title>","verdict":"<rust_verdict>","uuid":"<returned_uuid>"}

━━━ COMMITS TO PROCESS ━━━

Format: sha|date|author|subject|files_csv

BATCH
```
---

## Step 2: Summary

After all waves complete:

```bash
stored=$(ls "$WORKDIR/extracted/"*.json 2>/dev/null | wc -l)
skipped=$(ls "$WORKDIR/extracted/"*.skip 2>/dev/null | wc -l)
```

Report to user:
- Total commits processed, stored in Kodex, skipped
- List titles from all `*.json` files (the stored items)

---

## Error Handling

- If `git -C <repo>` fails: stop and report
- If a sub-agent fails to write output files: log missing SHAs and continue
- If `mcp__kodex__learn` fails: write the SHA to `$WORKDIR/failed.jsonl` and continue
- All `.json`/`.skip` files are idempotent — re-running skips already-processed SHAs
"#;

/// Claude Code commands installed alongside the main skill.
const CLAUDE_EXTRA_COMMANDS: &[(&str, &str)] =
    &[(".claude/commands/archaeology.md", ARCHAEOLOGY_SKILL_CONTENT)];

/// Install kodex: skill file + MCP server registration.
pub fn install(platform: Option<&str>, target_dir: &Path) -> String {
    let platform = platform.unwrap_or("claude");

    let rel_path = match PLATFORMS.iter().find(|(name, _)| *name == platform) {
        Some((_, path)) => *path,
        None => {
            let names: Vec<&str> = PLATFORMS.iter().map(|(n, _)| *n).collect();
            return format!(
                "Unknown platform '{platform}'. Supported: {}",
                names.join(", ")
            );
        }
    };

    let mut results = Vec::new();

    // 1. Install skill file
    let skill_path = target_dir.join(rel_path);
    if let Some(parent) = skill_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    if skill_path.exists() {
        let existing = std::fs::read_to_string(&skill_path).unwrap_or_default();
        if existing.contains("kodex") {
            results.push(format!(
                "Skill: already installed at {}",
                skill_path.display()
            ));
        } else {
            let mut content = existing;
            content.push_str("\n\n");
            content.push_str(SKILL_CONTENT);
            match std::fs::write(&skill_path, content) {
                Ok(()) => results.push(format!("Skill: appended to {}", skill_path.display())),
                Err(e) => results.push(format!("Skill: failed: {e}")),
            }
        }
    } else {
        match std::fs::write(&skill_path, SKILL_CONTENT) {
            Ok(()) => results.push(format!("Skill: installed to {}", skill_path.display())),
            Err(e) => results.push(format!("Skill: failed: {e}")),
        }
    }

    // 2. Add kodex directives to global CLAUDE.md
    if platform == "claude" {
        let claude_md = target_dir.join(".claude/CLAUDE.md");
        if let Some(parent) = claude_md.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let existing = std::fs::read_to_string(&claude_md).unwrap_or_default();
        if existing.contains("kodex") {
            results.push("CLAUDE.md: kodex directives already present".to_string());
        } else {
            let directive = format!("{CLAUDE_DIRECTIVE}\n{existing}");
            match std::fs::write(&claude_md, directive) {
                Ok(()) => results.push(format!(
                    "CLAUDE.md: added kodex directives to {}",
                    claude_md.display()
                )),
                Err(e) => results.push(format!("CLAUDE.md: failed: {e}")),
            }
        }
    }

    // 3. Install extra Claude Code commands (e.g. /archaeology)
    if platform == "claude" {
        for (rel_path, content) in CLAUDE_EXTRA_COMMANDS {
            let cmd_path = target_dir.join(rel_path);
            if let Some(parent) = cmd_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let needs_write = if cmd_path.exists() {
                // Overwrite if content has changed (e.g. after kodex upgrade)
                std::fs::read_to_string(&cmd_path)
                    .map(|existing| existing != *content)
                    .unwrap_or(true)
            } else {
                true
            };
            if needs_write {
                match std::fs::write(&cmd_path, content) {
                    Ok(()) => results.push(format!("Command: installed {}", cmd_path.display())),
                    Err(e) => results.push(format!("Command: failed {}: {e}", cmd_path.display())),
                }
            } else {
                results.push(format!("Command: up to date {}", cmd_path.display()));
            }
        }
    }

    // 4. Register MCP server (platform-specific)
    let mcp_result = match platform {
        "claude" => install_mcp_claude(target_dir),
        "cursor" => install_mcp_cursor(target_dir),
        "codex" => install_mcp_codex(target_dir),
        _ => "MCP: not supported for this platform (manual setup needed)".to_string(),
    };
    results.push(mcp_result);

    results.join("\n")
}

/// Uninstall kodex skill + MCP registration.
pub fn uninstall(platform: Option<&str>, target_dir: &Path) -> String {
    let platform = platform.unwrap_or("claude");

    let rel_path = match PLATFORMS.iter().find(|(name, _)| *name == platform) {
        Some((_, path)) => *path,
        None => return format!("Unknown platform '{platform}'"),
    };

    let mut results = Vec::new();

    // Remove skill file
    let skill_path = target_dir.join(rel_path);
    if skill_path.exists() {
        match std::fs::remove_file(&skill_path) {
            Ok(()) => results.push(format!("Skill: removed {}", skill_path.display())),
            Err(e) => results.push(format!("Skill: failed: {e}")),
        }
    } else {
        results.push("Skill: not installed".to_string());
    }

    // Remove extra Claude Code commands
    if platform == "claude" {
        for (rel_path, _) in CLAUDE_EXTRA_COMMANDS {
            let cmd_path = target_dir.join(rel_path);
            if cmd_path.exists() {
                match std::fs::remove_file(&cmd_path) {
                    Ok(()) => results.push(format!("Command: removed {}", cmd_path.display())),
                    Err(e) => results.push(format!("Command: failed {}: {e}", cmd_path.display())),
                }
            }
        }
    }

    // Remove MCP registration
    let mcp_result = match platform {
        "claude" => uninstall_mcp_claude(target_dir),
        "cursor" => uninstall_mcp_cursor(target_dir),
        "codex" => uninstall_mcp_codex(target_dir),
        _ => "MCP: manual removal needed".to_string(),
    };
    results.push(mcp_result);

    results.join("\n")
}

// --- Claude Code MCP ---

fn install_mcp_claude(target_dir: &Path) -> String {
    let kodex_bin = find_kodex_binary();
    let mut results = Vec::new();

    // 1. Register MCP server in ~/.claude.json (user scope)
    let claude_json_path = target_dir.join(".claude.json");
    let mut claude_json = if claude_json_path.exists() {
        let text = std::fs::read_to_string(&claude_json_path).unwrap_or_default();
        serde_json::from_str::<serde_json::Value>(&text).unwrap_or_else(|_| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };

    let cj_obj = claude_json.as_object_mut().unwrap();
    let already = cj_obj
        .get("mcpServers")
        .and_then(|v| v.as_object())
        .map(|s| s.contains_key("kodex"))
        .unwrap_or(false);

    if already {
        results.push("MCP: already registered in .claude.json".to_string());
    } else {
        let mcp_servers = cj_obj
            .entry("mcpServers")
            .or_insert_with(|| serde_json::json!({}));
        if let Some(servers) = mcp_servers.as_object_mut() {
            servers.insert(
                "kodex".to_string(),
                serde_json::json!({
                    "type": "stdio",
                    "command": kodex_bin,
                    "args": ["serve"]
                }),
            );
        }
        match serde_json::to_string_pretty(&claude_json) {
            Ok(json) => match std::fs::write(&claude_json_path, json) {
                Ok(()) => {
                    results.push(format!("MCP: registered in {}", claude_json_path.display()))
                }
                Err(e) => results.push(format!("MCP: failed to write: {e}")),
            },
            Err(e) => results.push(format!("MCP: failed to serialize: {e}")),
        }
    }

    // 2. Register hook in ~/.claude/settings.json
    let settings_path = target_dir.join(".claude/settings.json");
    if let Some(parent) = settings_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let mut settings = if settings_path.exists() {
        let text = std::fs::read_to_string(&settings_path).unwrap_or_default();
        serde_json::from_str::<serde_json::Value>(&text).unwrap_or_else(|_| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };

    let obj = settings.as_object_mut().unwrap();

    // Remove stale mcpServers from settings.json (wrong location)
    if obj.contains_key("mcpServers") {
        obj.remove("mcpServers");
    }

    let hooks = obj.entry("hooks").or_insert_with(|| serde_json::json!({}));
    let mut parts = Vec::new();
    if let Some(hooks_obj) = hooks.as_object_mut() {
        let wanted = [
            (
                "PostToolUse",
                "kodex import",
                serde_json::json!({
                    "matcher": "Write|Edit",
                    "hooks": [{
                        "type": "command",
                        "command": format!("{kodex_bin} import --hook")
                    }]
                }),
            ),
            (
                // Inject knowledge context as `additionalContext` on every session start.
                // `inline_top_k=3` includes full bodies for the 3 highest-priority entries
                // so Claude doesn't need a follow-up `recall` to actually use them.
                "SessionStart",
                "kodex context",
                serde_json::json!({
                    "hooks": [{
                        "type": "command",
                        "command": format!("{kodex_bin} context --inline-top-k 3 2>/dev/null")
                    }]
                }),
            ),
        ];
        for (event, marker, group) in wanted {
            if upsert_hook_group(hooks_obj, event, marker, group) {
                parts.push(event);
            }
        }
    }
    if !parts.is_empty() {
        match serde_json::to_string_pretty(&settings) {
            Ok(json) => match std::fs::write(&settings_path, &json) {
                Ok(()) => {
                    results.push(format!(
                        "Hook: registered {} in {}",
                        parts.join(" + "),
                        settings_path.display()
                    ));
                }
                Err(e) => results.push(format!("Hook: failed: {e}")),
            },
            Err(e) => results.push(format!("Hook: failed: {e}")),
        }
    } else {
        results.push("Hook: already registered".to_string());
    }

    // Always save settings.json (may have removed stale mcpServers)
    if let Ok(json) = serde_json::to_string_pretty(&settings) {
        let _ = std::fs::write(&settings_path, json);
    }

    results.join("\n")
}

/// Put kodex's hook group for `event` in place beside other tools' hooks.
/// A hook whose command contains `marker` is kodex's; an older kodex may have
/// written a different command, so those are replaced, not kept. Returns
/// whether anything changed.
fn upsert_hook_group(
    hooks: &mut serde_json::Map<String, serde_json::Value>,
    event: &str,
    marker: &str,
    group: serde_json::Value,
) -> bool {
    let groups = hooks.entry(event).or_insert_with(|| serde_json::json!([]));
    // Not an array: not a shape Claude Code reads, and not ours to rewrite.
    let Some(groups) = groups.as_array_mut() else {
        return false;
    };
    let is_ours = |h: &serde_json::Value| {
        h.get("command")
            .and_then(|c| c.as_str())
            .is_some_and(|c| c.contains(marker))
    };
    let has_ours = |g: &serde_json::Value| {
        g.get("hooks")
            .and_then(|hs| hs.as_array())
            .is_some_and(|hs| hs.iter().any(is_ours))
    };
    if groups.iter().filter(|g| has_ours(g)).eq([&group]) {
        return false;
    }
    // Drop kodex's hooks, and a group only when they were all it held.
    groups.retain_mut(|g| {
        let Some(hs) = g.get_mut("hooks").and_then(|hs| hs.as_array_mut()) else {
            return true;
        };
        let before = hs.len();
        hs.retain(|h| !is_ours(h));
        hs.len() == before || !hs.is_empty()
    });
    groups.push(group);
    true
}

fn uninstall_mcp_claude(target_dir: &Path) -> String {
    let mut results = Vec::new();

    // Remove from ~/.claude.json
    let claude_json_path = target_dir.join(".claude.json");
    if claude_json_path.exists() {
        if let Ok(text) = std::fs::read_to_string(&claude_json_path) {
            if let Ok(mut cj) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(servers) = cj.get_mut("mcpServers").and_then(|v| v.as_object_mut()) {
                    if servers.remove("kodex").is_some() {
                        if let Ok(json) = serde_json::to_string_pretty(&cj) {
                            let _ = std::fs::write(&claude_json_path, json);
                        }
                        results.push("MCP: removed from .claude.json".to_string());
                    }
                }
            }
        }
    }

    // Also clean from settings.json (legacy location)
    let settings_path = target_dir.join(".claude/settings.json");
    if settings_path.exists() {
        if let Ok(text) = std::fs::read_to_string(&settings_path) {
            if let Ok(mut settings) = serde_json::from_str::<serde_json::Value>(&text) {
                let mut changed = false;
                if let Some(servers) = settings
                    .get_mut("mcpServers")
                    .and_then(|v| v.as_object_mut())
                {
                    if servers.remove("kodex").is_some() {
                        changed = true;
                    }
                }
                if changed {
                    if let Ok(json) = serde_json::to_string_pretty(&settings) {
                        let _ = std::fs::write(&settings_path, json);
                    }
                    results.push("MCP: removed from .claude/settings.json (legacy)".to_string());
                }
            }
        }
    }

    if results.is_empty() {
        results.push("MCP: not registered".to_string());
    }

    results.join("\n")
}

// --- Cursor MCP ---

fn install_mcp_cursor(target_dir: &Path) -> String {
    let settings_path = target_dir.join(".cursor/mcp.json");
    if let Some(parent) = settings_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let mut settings = if settings_path.exists() {
        let text = std::fs::read_to_string(&settings_path).unwrap_or_default();
        serde_json::from_str::<serde_json::Value>(&text)
            .unwrap_or_else(|_| serde_json::json!({"mcpServers": {}}))
    } else {
        serde_json::json!({"mcpServers": {}})
    };

    let obj = settings.as_object_mut().unwrap();

    if let Some(servers) = obj.get("mcpServers").and_then(|v| v.as_object()) {
        if servers.contains_key("kodex") {
            return "MCP: already registered in .cursor/mcp.json".to_string();
        }
    }

    let kodex_bin = find_kodex_binary();

    let mcp_servers = obj
        .entry("mcpServers")
        .or_insert_with(|| serde_json::json!({}));
    if let Some(servers) = mcp_servers.as_object_mut() {
        servers.insert(
            "kodex".to_string(),
            serde_json::json!({
                "command": kodex_bin,
                "args": ["serve"]
            }),
        );
    }

    match serde_json::to_string_pretty(&settings) {
        Ok(json) => match std::fs::write(&settings_path, json) {
            Ok(()) => format!("MCP: registered in {}", settings_path.display()),
            Err(e) => format!("MCP: failed to write: {e}"),
        },
        Err(e) => format!("MCP: failed to serialize: {e}"),
    }
}

fn uninstall_mcp_cursor(target_dir: &Path) -> String {
    let settings_path = target_dir.join(".cursor/mcp.json");
    if !settings_path.exists() {
        return "MCP: no mcp.json".to_string();
    }

    let text = match std::fs::read_to_string(&settings_path) {
        Ok(t) => t,
        Err(_) => return "MCP: failed to read".to_string(),
    };

    let mut settings: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return "MCP: invalid JSON".to_string(),
    };

    if let Some(servers) = settings
        .get_mut("mcpServers")
        .and_then(|v| v.as_object_mut())
    {
        if servers.remove("kodex").is_some() {
            if let Ok(json) = serde_json::to_string_pretty(&settings) {
                let _ = std::fs::write(&settings_path, json);
            }
            return "MCP: removed from .cursor/mcp.json".to_string();
        }
    }

    "MCP: not registered".to_string()
}

// --- Codex MCP ---
//
// Codex CLI reads MCP server config from `~/.codex/config.toml`:
//
//     [mcp_servers.kodex]
//     command = "kodex"
//     args = ["serve"]
//
// We append/remove this section as plain text rather than pulling in a TOML
// parser — Codex's config is a flat collection of `[section]` blocks, and a
// `[mcp_servers.kodex]` table appended at EOF is always valid TOML regardless
// of what came before it.

fn has_mcp_kodex_section(text: &str) -> bool {
    text.lines().any(|line| {
        let t = line.trim();
        t == "[mcp_servers.kodex]" || t == "[mcp_servers.\"kodex\"]"
    })
}

fn install_mcp_codex(target_dir: &Path) -> String {
    let config_path = target_dir.join(".codex/config.toml");
    if let Some(parent) = config_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let existing = std::fs::read_to_string(&config_path).unwrap_or_default();
    if has_mcp_kodex_section(&existing) {
        return format!("MCP: already registered in {}", config_path.display());
    }

    let kodex_bin = find_kodex_binary();
    // TOML basic-string escaping (backslash + double-quote).
    let bin_escaped = kodex_bin.replace('\\', "\\\\").replace('"', "\\\"");

    let mut content = existing;
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    if !content.is_empty() {
        content.push('\n');
    }
    content.push_str("[mcp_servers.kodex]\n");
    content.push_str(&format!("command = \"{bin_escaped}\"\n"));
    content.push_str("args = [\"serve\"]\n");

    match std::fs::write(&config_path, content) {
        Ok(()) => format!("MCP: registered in {}", config_path.display()),
        Err(e) => format!("MCP: failed to write: {e}"),
    }
}

fn uninstall_mcp_codex(target_dir: &Path) -> String {
    let config_path = target_dir.join(".codex/config.toml");
    if !config_path.exists() {
        return "MCP: not registered".to_string();
    }
    let text = match std::fs::read_to_string(&config_path) {
        Ok(t) => t,
        Err(_) => return "MCP: failed to read".to_string(),
    };
    if !has_mcp_kodex_section(&text) {
        return "MCP: not registered".to_string();
    }

    let mut output = String::new();
    let mut skipping = false;
    for line in text.lines() {
        let trimmed = line.trim();
        let is_section_header = trimmed.starts_with('[') && trimmed.ends_with(']');
        if skipping {
            if is_section_header {
                skipping = false;
                output.push_str(line);
                output.push('\n');
            }
            // else: drop line (it belongs to [mcp_servers.kodex])
        } else if trimmed == "[mcp_servers.kodex]" || trimmed == "[mcp_servers.\"kodex\"]" {
            skipping = true;
            // Drop a single trailing blank line that was inserted by install().
            if output.ends_with("\n\n") {
                output.pop();
            }
        } else {
            output.push_str(line);
            output.push('\n');
        }
    }

    match std::fs::write(&config_path, output) {
        Ok(()) => format!("MCP: removed from {}", config_path.display()),
        Err(e) => format!("MCP: failed to write: {e}"),
    }
}

// --- Helpers ---

fn find_kodex_binary() -> String {
    // Try to find the kodex binary in common locations
    if let Ok(exe) = std::env::current_exe() {
        return exe.to_string_lossy().to_string();
    }
    // Fallback: assume it's in PATH
    "kodex".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_install_registers_session_start_hook() {
        let dir = TempDir::new().unwrap();
        let report = install_mcp_claude(dir.path());
        let settings_path = dir.path().join(".claude/settings.json");
        assert!(settings_path.exists(), "settings.json should be written");
        let text = std::fs::read_to_string(&settings_path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        let session_start = json
            .pointer("/hooks/SessionStart")
            .expect("SessionStart hook should be registered");
        assert!(session_start.is_array(), "SessionStart should be an array");
        let cmd = json
            .pointer("/hooks/SessionStart/0/hooks/0/command")
            .and_then(|v| v.as_str())
            .unwrap();
        assert!(
            cmd.contains("context"),
            "SessionStart command should call `context`: {cmd}"
        );
        assert!(
            cmd.contains("inline-top-k"),
            "SessionStart command should pass --inline-top-k: {cmd}"
        );
        // Sanity: report should mention SessionStart
        assert!(
            report.contains("SessionStart"),
            "report should mention SessionStart: {report}"
        );
    }

    #[test]
    fn test_install_idempotent() {
        let dir = TempDir::new().unwrap();
        let _first = install_mcp_claude(dir.path());
        let second = install_mcp_claude(dir.path());
        assert!(
            second.contains("already registered"),
            "second install should be a no-op for hooks: {second}"
        );
    }

    fn write_settings(dir: &Path, settings: serde_json::Value) -> std::path::PathBuf {
        let path = dir.join(".claude/settings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, settings.to_string()).unwrap();
        path
    }

    fn commands(settings: &serde_json::Value, event: &str) -> Vec<String> {
        settings["hooks"][event]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|g| g["hooks"].as_array().unwrap().iter())
            .map(|h| h["command"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn test_install_adds_hooks_beside_other_tools_hooks() {
        let dir = TempDir::new().unwrap();
        let path = write_settings(
            dir.path(),
            serde_json::json!({"hooks": {
                "SessionStart": [{"hooks": [{"type": "command", "command": "other-start"}]}],
                "PostToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "other-post"}]}]
            }}),
        );
        install_mcp_claude(dir.path());
        let settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let start = commands(&settings, "SessionStart");
        let post = commands(&settings, "PostToolUse");
        assert_eq!(start[0], "other-start");
        assert!(start[1].contains("context"), "{start:?}");
        assert_eq!(post[0], "other-post");
        assert!(post[1].ends_with("import --hook"), "{post:?}");
    }

    #[test]
    fn test_install_replaces_old_import_hook() {
        let dir = TempDir::new().unwrap();
        let old = "if echo \"$TOOL_INPUT\" | grep -q '.claude/memory'; then /x/kodex import 2>/dev/null; fi";
        let path = write_settings(
            dir.path(),
            serde_json::json!({"hooks": {"PostToolUse": [
                {"matcher": "Write", "hooks": [{"type": "command", "command": old}]}
            ]}}),
        );
        install_mcp_claude(dir.path());
        let settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let post = commands(&settings, "PostToolUse");
        assert_eq!(post.len(), 1, "{post:?}");
        assert!(post[0].ends_with("import --hook"), "{post:?}");
        assert_eq!(settings["hooks"]["PostToolUse"][0]["matcher"], "Write|Edit");
    }

    #[test]
    fn test_install_extra_commands() {
        let dir = TempDir::new().unwrap();
        let result = install(Some("claude"), dir.path());

        // archaeology.md should be installed
        let arch = dir.path().join(".claude/commands/archaeology.md");
        assert!(arch.exists(), "archaeology.md should be installed");
        let content = std::fs::read_to_string(&arch).unwrap();
        assert!(
            content.contains("Git Archaeology Pipeline"),
            "archaeology.md should contain pipeline content"
        );
        assert!(
            result.contains("Command: installed"),
            "install report should mention Command: installed: {result}"
        );

        // Second install with identical content → up to date (no overwrite)
        let result2 = install(Some("claude"), dir.path());
        assert!(
            result2.contains("Command: up to date"),
            "second install should report up to date: {result2}"
        );

        // Simulate stale file (content differs) → should overwrite
        std::fs::write(&arch, "stale content").unwrap();
        let result3 = install(Some("claude"), dir.path());
        assert!(
            result3.contains("Command: installed"),
            "install with stale file should overwrite: {result3}"
        );
        let updated = std::fs::read_to_string(&arch).unwrap();
        assert_ne!(
            updated, "stale content",
            "stale file should have been overwritten"
        );
    }

    #[test]
    fn test_install_mcp_codex_writes_section() {
        let dir = TempDir::new().unwrap();
        let report = install_mcp_codex(dir.path());
        assert!(report.contains("registered"), "report: {report}");

        let config = dir.path().join(".codex/config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(text.contains("[mcp_servers.kodex]"), "config: {text}");
        assert!(text.contains("args = [\"serve\"]"), "config: {text}");
    }

    #[test]
    fn test_install_mcp_codex_preserves_existing() {
        let dir = TempDir::new().unwrap();
        let config = dir.path().join(".codex/config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let prior = "[projects.\"/foo/bar\"]\ntrust_level = \"trusted\"\n";
        std::fs::write(&config, prior).unwrap();

        install_mcp_codex(dir.path());
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(
            text.contains("[projects.\"/foo/bar\"]"),
            "lost prior section: {text}"
        );
        assert!(
            text.contains("[mcp_servers.kodex]"),
            "missing kodex section: {text}"
        );
    }

    #[test]
    fn test_install_mcp_codex_idempotent() {
        let dir = TempDir::new().unwrap();
        let _first = install_mcp_codex(dir.path());
        let second = install_mcp_codex(dir.path());
        assert!(
            second.contains("already registered"),
            "second install should be a no-op: {second}"
        );
    }

    #[test]
    fn test_uninstall_mcp_codex_removes_section_only() {
        let dir = TempDir::new().unwrap();
        let config = dir.path().join(".codex/config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let prior = "[projects.\"/foo/bar\"]\ntrust_level = \"trusted\"\n";
        std::fs::write(&config, prior).unwrap();

        install_mcp_codex(dir.path());
        let report = uninstall_mcp_codex(dir.path());
        assert!(report.contains("removed"), "report: {report}");

        let text = std::fs::read_to_string(&config).unwrap();
        assert!(
            !text.contains("[mcp_servers.kodex]"),
            "kodex left behind: {text}"
        );
        assert!(
            text.contains("[projects.\"/foo/bar\"]"),
            "lost prior section: {text}"
        );
    }

    #[test]
    fn test_uninstall_mcp_codex_not_registered() {
        let dir = TempDir::new().unwrap();
        let report = uninstall_mcp_codex(dir.path());
        assert!(report.contains("not registered"), "report: {report}");
    }
}

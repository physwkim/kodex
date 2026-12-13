//! Bidirectional sync between Claude Code memories and kodex knowledge.

use std::path::{Path, PathBuf};

/// Mirror all Claude memory files into the kodex knowledge base (see
/// [`crate::storage::sync_imported_memories`]).
pub fn import_claude_memories(
    db_path: &Path,
) -> crate::error::Result<crate::storage::MemorySyncReport> {
    let claude_dir = dirs::home_dir().unwrap_or_default().join(".claude");
    import_memories_from(&claude_dir, db_path)
}

fn import_memories_from(
    claude_dir: &Path,
    db_path: &Path,
) -> crate::error::Result<crate::storage::MemorySyncReport> {
    if !claude_dir.is_dir() {
        return Ok(Default::default());
    }

    let mut memories = Vec::new();
    let mut unreadable = Vec::new();

    // Find all memory .md files (skip MEMORY.md index files)
    let memory_files = find_memory_files(claude_dir);

    for (file_path, project_hint) in &memory_files {
        let source = file_path
            .strip_prefix(claude_dir)
            .unwrap_or(file_path)
            .to_string_lossy()
            .into_owned();
        let content = match std::fs::read_to_string(file_path) {
            Ok(c) => c,
            Err(_) => {
                unreadable.push(source);
                continue;
            }
        };

        let (frontmatter, body) = parse_frontmatter_and_body(&content);

        let name = frontmatter.get("name").cloned().unwrap_or_default();
        let description = frontmatter.get("description").cloned().unwrap_or_default();
        let mem_type = frontmatter.get("type").cloned().unwrap_or_default();

        if name.is_empty() && description.is_empty() {
            continue;
        }

        let title = if !description.is_empty() {
            description.clone()
        } else {
            name.replace('_', " ")
        };

        let knowledge_type = match mem_type.as_str() {
            "feedback" => "preference",
            "project" => "context",
            "user" => "preference",
            "reference" => "api",
            other => other,
        };

        // Tag with source project if known
        let mut tags = vec!["imported".to_string(), "claude-memory".to_string()];
        if let Some(project) = project_hint {
            tags.push(format!("project:{project}"));
        }

        memories.push(crate::storage::ImportedMemory {
            source,
            title,
            knowledge_type: knowledge_type.to_string(),
            description: body,
            tags,
        });
    }

    crate::storage::sync_imported_memories(db_path, &memories, &unreadable)
}

/// Whether a Claude Code PostToolUse payload (the JSON a hook reads on stdin)
/// wrote a `.md` file in a memory directory. `MEMORY.md` counts: it is edited
/// when a memory is removed, and the import then prunes that entry.
pub fn hook_wrote_memory(payload: &str, claude_dir: &Path) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) else {
        return false;
    };
    let Some(path) = v.pointer("/tool_input/file_path").and_then(|p| p.as_str()) else {
        return false;
    };
    let path = Path::new(path);
    let Ok(rel) = path.strip_prefix(claude_dir) else {
        return false;
    };
    let parts: Vec<_> = rel.components().map(|c| c.as_os_str()).collect();
    let in_memory_dir = match parts.as_slice() {
        [dir, _] => *dir == "memory",
        [projects, _, dir, _] => *projects == "projects" && *dir == "memory",
        _ => false,
    };
    in_memory_dir && path.extension().is_some_and(|e| e == "md")
}

/// Find all memory .md files under ~/.claude/, with optional project hint.
fn find_memory_files(claude_dir: &Path) -> Vec<(PathBuf, Option<String>)> {
    let mut files = Vec::new();

    // Global memories: ~/.claude/memory/*.md
    let global_dir = claude_dir.join("memory");
    if global_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&global_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().map(|e| e == "md").unwrap_or(false)
                    && path.file_name().map(|n| n != "MEMORY.md").unwrap_or(false)
                {
                    files.push((path, None));
                }
            }
        }
    }

    // Project memories: ~/.claude/projects/*/memory/*.md
    let projects_dir = claude_dir.join("projects");
    if projects_dir.is_dir() {
        if let Ok(project_entries) = std::fs::read_dir(&projects_dir) {
            for project_entry in project_entries.flatten() {
                let project_path = project_entry.path();
                let project_name = project_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .trim_start_matches('-')
                    .replace("-Users-stevek-codes-", "")
                    .replace('-', "/");

                let memory_dir = project_path.join("memory");
                if memory_dir.is_dir() {
                    if let Ok(entries) = std::fs::read_dir(&memory_dir) {
                        for entry in entries.flatten() {
                            let path = entry.path();
                            if path.extension().map(|e| e == "md").unwrap_or(false)
                                && path.file_name().map(|n| n != "MEMORY.md").unwrap_or(false)
                            {
                                let hint = if project_name.is_empty() {
                                    None
                                } else {
                                    Some(project_name.clone())
                                };
                                files.push((path, hint));
                            }
                        }
                    }
                }
            }
        }
    }

    files
}

/// Parse YAML frontmatter and body from a markdown file.
fn parse_frontmatter_and_body(
    content: &str,
) -> (std::collections::HashMap<String, String>, String) {
    let map = crate::vault::parse_frontmatter(content);
    // Extract body: skip past closing ---
    let body = if let Some(rest) = content.strip_prefix("---") {
        match rest.find("\n---") {
            Some(pos) => rest[pos + 4..].trim().to_string(),
            None => content.to_string(),
        }
    } else {
        content.to_string()
    };
    (map, body)
}

/// Export kodex knowledge to Claude Code memory format (~/.claude/memory/).
/// Returns count of exported entries.
pub fn export_to_claude_memories(db_path: &Path) -> crate::error::Result<usize> {
    let data = crate::storage::load(db_path)?;

    if data.knowledge.is_empty() {
        return Ok(0);
    }

    let memory_dir = dirs::home_dir().unwrap_or_default().join(".claude/memory");
    std::fs::create_dir_all(&memory_dir)?;

    let mut count = 0;

    for entry in &data.knowledge {
        // Skip already-imported entries (avoid circular sync)
        if entry
            .tags
            .iter()
            .any(|t| t == "imported" || t == "claude-memory")
        {
            continue;
        }

        let mem_type = match entry.knowledge_type.as_str() {
            "preference" => "feedback",
            "context" => "project",
            "api" => "reference",
            _ => "feedback",
        };

        let safe_name = entry
            .title
            .to_lowercase()
            .replace(|c: char| !c.is_alphanumeric() && c != '_', "_")
            .trim_matches('_')
            .to_string();

        let filename = format!("kodex_{safe_name}.md");
        let filepath = memory_dir.join(&filename);

        // Don't overwrite if already exists with same content
        if filepath.exists() {
            let existing = std::fs::read_to_string(&filepath).unwrap_or_default();
            if existing.contains(&entry.title) {
                continue;
            }
        }

        let md = format!(
            "---\n\
             name: kodex_{safe_name}\n\
             description: {title}\n\
             type: {mem_type}\n\
             ---\n\n\
             {desc}\n",
            title = entry.title,
            desc = entry.description,
        );

        std::fs::write(&filepath, md)?;
        count += 1;
    }

    // Update MEMORY.md index
    if count > 0 {
        update_memory_index(&memory_dir)?;
    }

    Ok(count)
}

/// Update ~/.claude/memory/MEMORY.md with kodex entries.
fn update_memory_index(memory_dir: &Path) -> crate::error::Result<()> {
    let index_path = memory_dir.join("MEMORY.md");
    let mut content = if index_path.exists() {
        std::fs::read_to_string(&index_path).unwrap_or_default()
    } else {
        String::new()
    };

    // Read all kodex_ files
    if let Ok(entries) = std::fs::read_dir(memory_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("kodex_") && name.ends_with(".md") {
                let link = format!("- [{}]({})", name.trim_end_matches(".md"), name);
                if !content.contains(&link) {
                    content.push_str(&format!("{link}\n"));
                }
            }
        }
    }

    std::fs::write(index_path, content)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{load_knowledge_only, MemorySyncReport};
    use crate::types::{KnowledgeEntry, KodexData};
    use tempfile::TempDir;

    /// Make the db hold exactly `data`.
    fn seed(db: &Path, data: &KodexData) -> crate::error::Result<()> {
        crate::storage::write(db, crate::storage::Scope::All, |d| {
            *d = data.clone();
            Ok(crate::storage::Txn::Commit(()))
        })
    }

    struct Fixture {
        _dir: TempDir,
        claude: PathBuf,
        db: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = TempDir::new().unwrap();
        let claude = dir.path().join(".claude");
        std::fs::create_dir_all(claude.join("projects/-p/memory")).unwrap();
        let db = dir.path().join("kodex.db");
        seed(&db, &KodexData::default()).unwrap();
        Fixture {
            _dir: dir,
            claude,
            db,
        }
    }

    fn write_memory(f: &Fixture, file: &str, description: &str, body: &str) {
        let md =
            format!("---\nname: n\ndescription: {description}\ntype: project\n---\n\n{body}\n");
        std::fs::write(f.claude.join("projects/-p/memory").join(file), md).unwrap();
    }

    fn import(f: &Fixture) -> MemorySyncReport {
        import_memories_from(&f.claude, &f.db).unwrap()
    }

    fn entries(f: &Fixture) -> Vec<KnowledgeEntry> {
        load_knowledge_only(&f.db).unwrap().knowledge
    }

    fn report(added: usize, updated: usize, removed: usize, unchanged: usize) -> MemorySyncReport {
        MemorySyncReport {
            added,
            updated,
            removed,
            unchanged,
        }
    }

    #[test]
    fn second_import_of_same_files_changes_nothing() {
        let f = fixture();
        write_memory(&f, "a.md", "alpha fact", "body a");
        write_memory(&f, "b.md", "beta fact", "body b");
        assert_eq!(import(&f), report(2, 0, 0, 0));
        assert_eq!(import(&f), report(0, 0, 0, 2));
        assert_eq!(entries(&f).len(), 2);
    }

    #[test]
    fn edited_file_updates_its_entry_in_place() {
        let f = fixture();
        write_memory(&f, "a.md", "alpha fact", "old body");
        import(&f);
        let uuid = entries(&f)[0].uuid.clone();
        write_memory(&f, "a.md", "alpha fact, revised", "new body");
        assert_eq!(import(&f), report(0, 1, 0, 0));
        let after = entries(&f);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].uuid, uuid);
        assert_eq!(after[0].title, "alpha fact, revised");
        assert_eq!(after[0].description, "new body");
    }

    #[test]
    fn deleted_file_removes_its_entry_and_links() {
        let f = fixture();
        write_memory(&f, "a.md", "alpha fact", "body a");
        write_memory(&f, "b.md", "beta fact", "body b");
        import(&f);
        let gone = entries(&f)
            .into_iter()
            .find(|k| k.title == "beta fact")
            .unwrap()
            .uuid;
        std::fs::remove_file(f.claude.join("projects/-p/memory/b.md")).unwrap();
        assert_eq!(import(&f), report(0, 0, 1, 1));
        let data = load_knowledge_only(&f.db).unwrap();
        assert_eq!(data.knowledge.len(), 1);
        assert!(!data
            .links
            .iter()
            .any(|l| l.knowledge_uuid == gone || l.node_uuid == gone));
    }

    #[test]
    fn entry_imported_without_file_tag_is_adopted_by_title() {
        let f = fixture();
        write_memory(&f, "a.md", "alpha fact", "body a");
        let legacy = KnowledgeEntry {
            uuid: "legacy-1".into(),
            title: "alpha fact".into(),
            knowledge_type: "context".into(),
            description: "body a".into(),
            tags: vec!["imported".into(), "claude-memory".into()],
            status: "active".into(),
            ..Default::default()
        };
        let duplicate = KnowledgeEntry {
            uuid: "legacy-2".into(),
            ..legacy.clone()
        };
        seed(
            &f.db,
            &KodexData {
                knowledge: vec![legacy, duplicate],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(import(&f), report(0, 1, 1, 0));
        let after = entries(&f);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].uuid, "legacy-1");
    }

    #[test]
    fn comma_in_file_name_survives_the_tag_round_trip() {
        let f = fixture();
        write_memory(&f, "a,b.md", "comma fact", "body");
        assert_eq!(import(&f), report(1, 0, 0, 0));
        assert_eq!(import(&f), report(0, 0, 0, 1));
    }

    fn payload(path: &str) -> String {
        serde_json::json!({"tool_name": "Write", "tool_input": {"file_path": path}}).to_string()
    }

    #[test]
    fn hook_fires_for_project_and_global_memory_files() {
        let claude = Path::new("/h/.claude");
        assert!(hook_wrote_memory(
            &payload("/h/.claude/projects/-h-work/memory/fact.md"),
            claude
        ));
        assert!(hook_wrote_memory(
            &payload("/h/.claude/memory/fact.md"),
            claude
        ));
        assert!(hook_wrote_memory(
            &payload("/h/.claude/projects/-h-work/memory/MEMORY.md"),
            claude
        ));
    }

    #[test]
    fn hook_ignores_other_writes() {
        let claude = Path::new("/h/.claude");
        assert!(!hook_wrote_memory(
            &payload("/h/work/memory/fact.md"),
            claude
        ));
        assert!(!hook_wrote_memory(&payload("/h/.claude/CLAUDE.md"), claude));
        assert!(!hook_wrote_memory(
            &payload("/h/.claude/projects/-h-work/memory/notes.txt"),
            claude
        ));
        assert!(!hook_wrote_memory(
            &payload("/h/.claude/projects/-h-work/memory/sub/fact.md"),
            claude
        ));
        assert!(!hook_wrote_memory(r#"{"tool_input":{}}"#, claude));
        assert!(!hook_wrote_memory("not json", claude));
    }

    #[test]
    fn entry_not_managed_by_import_is_left_alone() {
        let f = fixture();
        let learned = KnowledgeEntry {
            uuid: "learned-1".into(),
            title: "learned by an agent".into(),
            knowledge_type: "pattern".into(),
            status: "active".into(),
            ..Default::default()
        };
        seed(
            &f.db,
            &KodexData {
                knowledge: vec![learned],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(import(&f), report(0, 0, 0, 0));
        assert_eq!(entries(&f).len(), 1);
    }
}

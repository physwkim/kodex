#[cfg(feature = "embeddings")]
pub mod embed;
pub mod query;
pub mod run;
pub mod serve;
pub mod workspace;

use std::path::{Path, PathBuf};

/// A command step failed, its error printed. The command goes on with what
/// it still can, and `main` exits non-zero.
#[derive(Debug)]
pub struct Failed;

/// What a command reports to `main`, the one place that sets the exit status.
pub type Outcome = Result<(), Failed>;

/// Print a step's error and mark the command failed.
pub fn failed(msg: impl std::fmt::Display) -> Failed {
    eprintln!("{msg}");
    Failed
}

/// Helper: load graph with error message.
pub fn load_graph(graph_path: &Path) -> Result<kodex::graph::KodexGraph, Failed> {
    kodex::serve::load_graph_smart(graph_path)
        .map_err(|e| failed(format!("Failed to load graph: {e}")))
}

/// Helper: generate community labels from graph.
pub fn community_labels(
    graph: &kodex::graph::KodexGraph,
    communities: &std::collections::HashMap<usize, Vec<String>>,
) -> std::collections::HashMap<usize, String> {
    communities
        .iter()
        .map(|(&cid, nodes)| {
            let label = nodes
                .first()
                .and_then(|nid| graph.get_node(nid))
                .map(|n| n.label.clone())
                .unwrap_or_else(|| format!("Community {cid}"));
            (cid, label)
        })
        .collect()
}

pub fn path(source: &str, target: &str, graph_path: &Path) -> Outcome {
    let graph = load_graph(graph_path)?;
    let src_nodes = kodex::serve::score_nodes(&graph, &[source.to_lowercase()]);
    let tgt_nodes = kodex::serve::score_nodes(&graph, &[target.to_lowercase()]);

    match (src_nodes.first(), tgt_nodes.first()) {
        (Some((_, src_id)), Some((_, tgt_id))) => {
            let src_idx = graph.node_index.get(src_id);
            let tgt_idx = graph.node_index.get(tgt_id);
            if let (Some(&si), Some(&ti)) = (src_idx, tgt_idx) {
                if let Some(result) =
                    petgraph::algo::astar(&graph.inner, si, |n| n == ti, |_| 1, |_| 0)
                {
                    println!("Path ({} hops):", result.0);
                    for idx in &result.1 {
                        let node = &graph.inner[*idx];
                        println!("  -> {} ({})", node.label, node.source_file);
                    }
                } else {
                    println!("No path found between '{source}' and '{target}'");
                }
            }
        }
        _ => println!("Could not find nodes matching '{source}' and/or '{target}'"),
    }
    Ok(())
}

pub fn explain(node_label: &str, graph_path: &Path) -> Outcome {
    let graph = load_graph(graph_path)?;
    let matches = kodex::serve::score_nodes(&graph, &[node_label.to_lowercase()]);
    if let Some((_, node_id)) = matches.first() {
        if let Some(node) = graph.get_node(node_id) {
            println!("Node: {}", node.label);
            println!("File: {}", node.source_file);
            println!("Type: {}", node.file_type);
            if let Some(loc) = &node.source_location {
                println!("Location: {loc}");
            }
            println!("Degree: {}", graph.degree(node_id));

            let neighbors = graph.neighbors(node_id);
            if !neighbors.is_empty() {
                println!("\nNeighbors ({}):", neighbors.len());
                for nid in &neighbors {
                    if let Some(n) = graph.get_node(nid) {
                        let edge_info = graph
                            .edges()
                            .find(|(s, t, _)| {
                                (*s == *node_id && *t == *nid) || (*t == *node_id && *s == *nid)
                            })
                            .map(|(_, _, e)| format!(" [{}] {}", e.confidence, e.relation))
                            .unwrap_or_default();
                        println!("  {} ({}){edge_info}", n.label, n.source_file);
                    }
                }
            }
        }
    } else {
        println!("No node found matching '{node_label}'");
    }
    Ok(())
}

pub fn benchmark(graph_path: &Path) -> Outcome {
    let graph = load_graph(graph_path)?;
    let result = kodex::benchmark::run_benchmark(&graph, None, None);
    kodex::benchmark::print_benchmark(&result);
    Ok(())
}

pub fn update(path: &Path) -> Outcome {
    println!(
        "kodex update: re-extracting code files in {}",
        path.display()
    );

    let detection = kodex::detect::detect(path, false);
    let code_paths: Vec<PathBuf> = detection.files.code.iter().map(PathBuf::from).collect();

    if code_paths.is_empty() {
        println!("  no code files found");
        return Ok(());
    }

    #[cfg(feature = "extract")]
    {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let project_name = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");

        println!("  extracting {} code files...", code_paths.len());
        let mut extraction = kodex::extract::extract(&code_paths, Some(path));
        // Tag with project name (same normalization as run.rs)
        let path_str = path.to_str().unwrap_or("");
        for node in &mut extraction.nodes {
            if !node.source_file.starts_with(project_name) {
                let relative = node
                    .source_file
                    .strip_prefix(path_str)
                    .unwrap_or(&node.source_file)
                    .trim_start_matches('/');
                node.source_file = format!("{project_name}/{relative}");
            }
        }
        for edge in &mut extraction.edges {
            if !edge.source_file.starts_with(project_name) {
                let relative = edge
                    .source_file
                    .strip_prefix(path_str)
                    .unwrap_or(&edge.source_file)
                    .trim_start_matches('/');
                edge.source_file = format!("{project_name}/{relative}");
            }
        }

        let db = kodex::registry::global_db();
        match kodex::storage::merge_project(&db, project_name, &extraction) {
            Ok(()) => println!(
                "  merged: {} nodes, {} edges",
                extraction.nodes.len(),
                extraction.edges.len()
            ),
            Err(e) => return Err(failed(format!("  merge error: {e}"))),
        }
    }

    #[cfg(not(feature = "extract"))]
    println!("  extract feature not enabled");
    Ok(())
}

/// Re-extract + ingest if cwd is a registered kodex project.
///
/// Designed for git hook context: silently no-ops when the current repo isn't
/// registered, so a global `core.hooksPath` can be set without affecting
/// unrelated repos. Opt-in is implicit — `kodex run <path>` registers the
/// project, after which commits there auto-update the graph.
///
/// Sibling-repo guard: when the registered entry is a directory that *contains*
/// the current git repo (e.g. `~/codes` registered, commit fired in
/// `~/codes/graphify/.git/`), the resolved entry is an ancestor of an
/// unrelated nested project. Updating the entry in that case re-extracts every
/// sibling under the umbrella, which is rarely intended and can blow the stack
/// on large monorepos. We detect this by comparing git toplevel paths and
/// skip when they differ.
pub fn auto_update() -> Outcome {
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(_) => return Ok(()),
    };

    let Some(entry) = kodex::registry::entry_for_dir(&cwd) else {
        return Ok(());
    };

    let project_path = entry.path;

    // Skip when cwd's git repo and the registered entry's git repo differ.
    // Returns None when either path isn't inside a git working tree — in that
    // case we fall through and update (preserves the rare case of a registered
    // non-git directory).
    let cwd_git = git_toplevel(&cwd);
    let entry_git = git_toplevel(&project_path);
    if let (Some(c), Some(e)) = (&cwd_git, &entry_git) {
        if c != e {
            eprintln!(
                "kodex auto-update: skipping — cwd's git repo ({}) differs from \
                 registered entry's git repo ({}). The registered path is an \
                 ancestor of an unrelated nested repo. Run `kodex run <path>` \
                 inside the nested repo to register it directly.",
                c.display(),
                e.display()
            );
            return Ok(());
        }
    }

    let mut outcome = update(&project_path);

    let db = kodex::registry::global_db();
    if db.exists() {
        match kodex::ingest_knowledge::ingest_project(&db, &project_path, 5) {
            Ok(0) => {}
            Ok(n) => println!("  ingested {n} knowledge entries"),
            Err(e) => outcome = Err(failed(format!("  ingest error: {e}"))),
        }

        // Delta-encode new/changed chunks so `semantic_search` stays current
        // after every commit. Skips already-embedded rows via MODEL_ID check.
        #[cfg(feature = "embeddings")]
        {
            let _ = embed::embed_nodes(&db, None, true);
            let _ = embed::embed_chunks(&db, true);
        }
    }
    outcome
}

/// Return the git working-tree root containing `p`, or `None` if `p` is not
/// inside a git repo (or git is unavailable). Used by `auto_update` to detect
/// the sibling-repo case described above.
fn git_toplevel(p: &std::path::Path) -> Option<std::path::PathBuf> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(p)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let s = String::from_utf8(output.stdout).ok()?.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(std::path::PathBuf::from(s))
    }
}

pub fn cluster_only(_path: &Path) -> Outcome {
    let db = kodex::registry::global_db();
    if !db.exists() {
        return Err(failed("No kodex.db found. Run `kodex run` first."));
    }
    // Every graph write stores the partition of the graph it writes, so
    // rewriting the graph tables is what re-clusters them.
    if let Err(e) = kodex::storage::write(&db, kodex::storage::Scope::All, |_| {
        Ok(kodex::storage::Txn::Commit(()))
    }) {
        return Err(failed(format!("  save error: {e}")));
    }
    let graph = load_graph(&db)?;

    let communities = kodex::serve::communities_from_graph(&graph);
    let cohesion = kodex::cluster::score_all(&graph, &communities);
    println!("Re-clustered: {} communities", communities.len());
    for (cid, nodes) in &communities {
        let coh = cohesion.get(cid).copied().unwrap_or(0.0);
        println!(
            "  Community {cid}: {} nodes (cohesion {coh:.2})",
            nodes.len()
        );
    }
    println!("  saved to {}", db.display());
    Ok(())
}

#[allow(unused_variables)]
pub fn add(url: &str, author: Option<&str>, contributor: Option<&str>, dir: &Path) -> Outcome {
    let url_type = kodex::ingest::detect_url_type(url);
    println!("kodex add: fetching {url} (type: {url_type})");

    #[cfg(feature = "fetch")]
    {
        match kodex::ingest::ingest(url, dir, author, contributor) {
            Ok(path) => println!("  saved to {}", path.display()),
            Err(e) => return Err(failed(format!("  fetch failed: {e}"))),
        }
    }

    #[cfg(not(feature = "fetch"))]
    {
        if let Err(e) = kodex::security::validate_url(url) {
            return Err(failed(format!("URL validation failed: {e}")));
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let safe_name: String = url
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
            .take(50)
            .collect();
        let filename = format!("{url_type}_{safe_name}_{now}.md");
        let out_path = dir.join(&filename);
        let content = format!("---\nsource_url: \"{url}\"\ntype: {url_type}\ncaptured_at: {now}\n---\n\n# {url}\n\nFetch feature not enabled.\n");
        match std::fs::write(&out_path, &content) {
            Ok(()) => println!("  saved stub to {}", out_path.display()),
            Err(e) => return Err(failed(format!("  failed to save: {e}"))),
        }
    }
    Ok(())
}

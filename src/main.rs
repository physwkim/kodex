mod commands;

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "kodex",
    version,
    about = "AI knowledge graph with persistent memory across sessions"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Target path to analyze (default command: run full pipeline)
    path: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Commands {
    /// Full pipeline: detect → extract → build → cluster → analyze → embed → export
    Run {
        /// Target directory to analyze
        path: PathBuf,
        /// Skip the embed step (BGE-small encoding for `semantic_search`).
        /// First-time encoding downloads ~30 MB and takes proportional time;
        /// subsequent runs only encode new/changed chunks. Use this in CI or
        /// when you only need keyword/graph retrieval.
        #[arg(long)]
        no_embed: bool,
    },
    /// Query the knowledge graph
    Query {
        /// Question to search for
        question: String,
        /// Use DFS instead of BFS
        #[arg(long)]
        dfs: bool,
        /// Token budget for output
        #[arg(long, default_value_t = 2000)]
        budget: usize,
        /// Path to graph data
        #[arg(long)]
        graph: Option<PathBuf>,
    },
    /// Find shortest path between two nodes
    Path {
        source: String,
        target: String,
        #[arg(long)]
        graph: Option<PathBuf>,
    },
    /// Explain a node and its neighbors
    Explain {
        node: String,
        #[arg(long)]
        graph: Option<PathBuf>,
    },
    /// Watch directory for changes and auto-rebuild
    Watch {
        path: PathBuf,
        #[arg(long, default_value_t = 3.0)]
        debounce: f64,
        #[arg(long)]
        vault: Option<PathBuf>,
    },
    /// Measure token reduction benchmark
    Benchmark {
        #[arg()]
        graph: Option<PathBuf>,
    },
    /// Manage git hooks
    Hook {
        #[arg(default_value = "status")]
        action: String,
        /// Operate on global hooks (`~/.kodex/git-hooks` via `core.hooksPath`)
        /// instead of the current repo's `.git/hooks`.
        #[arg(long)]
        global: bool,
    },
    /// Re-extract + ingest if cwd is a registered kodex project
    /// (no-op otherwise). Used by git hooks.
    AutoUpdate,
    /// Re-extract code files only (AST, no LLM)
    Update { path: PathBuf },
    /// Rerun clustering on existing graph
    ClusterOnly { path: PathBuf },
    /// Fetch URL and add to corpus
    Add {
        url: String,
        #[arg(long)]
        author: Option<String>,
        #[arg(long)]
        contributor: Option<String>,
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Install skill to AI editor platform
    Install {
        #[arg(default_value = "claude")]
        platform: String,
    },
    /// Manage multi-project workspace
    Workspace {
        action: String,
        #[arg(long)]
        vault: Option<PathBuf>,
    },
    /// Start MCP stdio server
    Serve {
        #[arg()]
        graph: Option<PathBuf>,
    },
    /// List registered projects
    List,
    /// Forget (delete) knowledge
    Forget {
        /// Title to match (substring)
        #[arg(long)]
        title: Option<String>,
        /// Knowledge type to match
        #[arg(long, name = "type")]
        ktype: Option<String>,
        /// Project name to match
        #[arg(long)]
        project: Option<String>,
        /// Remove entries below this confidence
        #[arg(long)]
        below: Option<f64>,
    },
    /// Import Claude Code memories into kodex
    Import {
        /// Read a Claude Code PostToolUse hook payload on stdin; import, quietly,
        /// only when the tool wrote under a memory directory
        #[arg(long)]
        hook: bool,
    },
    /// Export kodex knowledge to Claude Code memories
    Export,
    /// Ingest knowledge from git commits and README
    Ingest {
        #[arg(default_value = ".")]
        path: PathBuf,
        #[arg(long, default_value_t = 100)]
        max_commits: usize,
    },
    /// Run actor daemon (internal, started by serve)
    Actor,
    /// Embed code symbols as a candidate pre-filter for cross-language
    /// semantic search. Only useful at scale (hundreds of gaps); for small
    /// counts the LLM's reasoning over `with_signature` output is better.
    /// Requires `embeddings` Cargo feature.
    Embed {
        /// Limit to nodes whose source_file matches this substring
        #[arg(long)]
        source_pattern: Option<String>,
        /// Embed only nodes that don't already have a stored embedding
        #[arg(long, default_value_t = true)]
        skip_existing: bool,
    },
    /// Print knowledge context summary (for SessionStart hooks)
    Context {
        #[arg(long, default_value_t = 20)]
        max_items: usize,
        /// Inline full descriptions for the top-K most useful entries (0 = none).
        #[arg(long, default_value_t = 0)]
        inline_top_k: usize,
    },
}

fn resolve_db(graph: &Option<PathBuf>) -> PathBuf {
    graph.clone().unwrap_or_else(kodex::registry::global_db)
}

fn main() -> std::process::ExitCode {
    // Before anything can replace the executable: any command may later
    // spawn the actor from this path.
    kodex::actor::exe_path();
    let cli = Cli::parse();
    match dispatch(cli) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(commands::Failed) => std::process::ExitCode::FAILURE,
    }
}

/// Run the command. A failed step has printed its error and fails it, so
/// a script or hook running kodex sees the failure.
fn dispatch(cli: Cli) -> commands::Outcome {
    use commands::failed;
    match cli.command {
        Some(Commands::Run { path, no_embed }) => commands::run::run_pipeline(&path, no_embed)?,
        Some(Commands::Query {
            question,
            dfs,
            budget,
            graph,
        }) => {
            commands::query::query(&question, dfs, budget, &resolve_db(&graph))?;
        }
        Some(Commands::Path {
            source,
            target,
            graph,
        }) => commands::path(&source, &target, &resolve_db(&graph))?,
        Some(Commands::Explain { node, graph }) => commands::explain(&node, &resolve_db(&graph))?,
        Some(Commands::Watch {
            path,
            debounce,
            vault,
        }) => {
            if let Err(e) = kodex::watch::watch(&path, debounce, vault.as_deref()) {
                return Err(failed(format!("Watch error: {e}")));
            }
        }
        Some(Commands::Benchmark { graph }) => commands::benchmark(&resolve_db(&graph))?,
        Some(Commands::Hook { action, global }) => {
            let result = if global {
                match action.as_str() {
                    "install" => kodex::hooks::install_global(),
                    "uninstall" => kodex::hooks::uninstall_global(),
                    _ => kodex::hooks::status_global(),
                }
            } else {
                let path = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                match action.as_str() {
                    "install" => kodex::hooks::install(&path),
                    "uninstall" => kodex::hooks::uninstall(&path),
                    _ => kodex::hooks::status(&path),
                }
            };
            println!("{result}");
        }
        Some(Commands::AutoUpdate) => commands::auto_update()?,
        Some(Commands::Update { path }) => commands::update(&path)?,
        Some(Commands::ClusterOnly { path }) => commands::cluster_only(&path)?,
        Some(Commands::Add {
            url,
            author,
            contributor,
            dir,
        }) => {
            commands::add(&url, author.as_deref(), contributor.as_deref(), &dir)?;
        }
        Some(Commands::Install { platform }) => {
            let home = dirs::home_dir()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            println!("{}", kodex::install::install(Some(&platform), &home));
            println!(
                "Git hook: {}",
                kodex::hooks::install_global().replace('\n', "; ")
            );
        }
        Some(Commands::Workspace { action, vault }) => {
            commands::workspace::workspace(&action, vault.as_deref())?;
        }
        Some(Commands::Serve { graph }) => commands::serve::serve(&resolve_db(&graph))?,
        Some(Commands::List) => {
            let entries = kodex::registry::list();
            if entries.is_empty() {
                println!("No projects registered. Run `kodex run <path>` first.");
            } else {
                println!("Registered projects ({}):", entries.len());
                for (key, entry) in &entries {
                    println!("  {key}: {}", entry.path.display());
                }
                println!("\nKnowledge: {}", kodex::registry::global_db().display());
            }
        }
        Some(Commands::Forget {
            title,
            ktype,
            project,
            below,
        }) => {
            let db = kodex::registry::global_db();
            match kodex::storage::forget_knowledge(
                &db,
                title.as_deref(),
                ktype.as_deref(),
                project.as_deref(),
                below,
            ) {
                Ok(0) => println!("No matching knowledge found."),
                Ok(n) => println!("Removed {n} knowledge entries."),
                Err(e) => return Err(failed(format!("Error: {e}"))),
            }
        }
        Some(Commands::Import { hook }) => {
            if hook {
                let mut payload = String::new();
                let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut payload);
                let claude_dir = dirs::home_dir().unwrap_or_default().join(".claude");
                if !kodex::import::hook_wrote_memory(&payload, &claude_dir) {
                    return Ok(());
                }
            }
            let db = kodex::registry::global_db();
            if !db.exists() {
                return Err(failed("No kodex.db found. Run `kodex run` first."));
            }
            let report =
                kodex::actor::call("import_memories", serde_json::json!({})).and_then(|r| {
                    Ok(serde_json::from_value::<kodex::storage::MemorySyncReport>(
                        r,
                    )?)
                });
            match report {
                Ok(_) if hook => {}
                Ok(r) => println!(
                    "Claude memories: {} added, {} updated, {} removed, {} unchanged",
                    r.added, r.updated, r.removed, r.unchanged
                ),
                Err(e) => return Err(failed(format!("Import error: {e}"))),
            }
        }
        Some(Commands::Export) => {
            let db = kodex::registry::global_db();
            if !db.exists() {
                return Err(failed("No kodex.db found. Run `kodex run` first."));
            }
            match kodex::import::export_to_claude_memories(&db) {
                Ok(0) => println!("No new knowledge to export."),
                Ok(n) => println!("Exported {n} entries to ~/.claude/memory/"),
                Err(e) => return Err(failed(format!("Export error: {e}"))),
            }
        }
        Some(Commands::Ingest { path, max_commits }) => {
            let db = kodex::registry::global_db();
            if !db.exists() {
                return Err(failed("No kodex.db found. Run `kodex run` first."));
            }
            match kodex::ingest_knowledge::ingest_project(&db, &path, max_commits) {
                Ok(0) => println!("No new knowledge to ingest."),
                Ok(n) => println!("Ingested {n} knowledge entries from git/README"),
                Err(e) => return Err(failed(format!("Ingest error: {e}"))),
            }
        }
        Some(Commands::Actor) => kodex::actor::run_actor().map_err(failed)?,
        Some(Commands::Embed {
            source_pattern,
            skip_existing,
        }) => {
            #[cfg(feature = "embeddings")]
            {
                let db = kodex::registry::global_db();
                let mut outcome = Ok(());
                match commands::embed::embed_nodes(&db, source_pattern.as_deref(), skip_existing) {
                    Ok(n) => println!("Embedded {n} nodes."),
                    Err(e) => outcome = Err(failed(format!("Embed error: {e}"))),
                }
                // Also embed chunks (chunk-level semantic retrieval). Both passes
                // share the BGE-small model load — the second `Embedder::new()`
                // call inside `embed_chunks` is cheap because the ONNX session
                // cache is process-local and the model is already on disk.
                match commands::embed::embed_chunks(&db, skip_existing) {
                    Ok(n) => println!("Embedded {n} chunks."),
                    Err(e) => outcome = Err(failed(format!("Embed chunks error: {e}"))),
                }
                outcome?;
            }
            #[cfg(not(feature = "embeddings"))]
            {
                let _ = (source_pattern, skip_existing);
                return Err(failed(
                    "kodex was built without the `embeddings` feature. Reinstall with: \
                     cargo install kodex --features embeddings",
                ));
            }
        }
        Some(Commands::Context {
            max_items,
            inline_top_k,
        }) => {
            let db = kodex::registry::global_db();
            print!(
                "{}",
                kodex::learn::knowledge_context(&db, max_items, inline_top_k)
            );
        }
        None => {
            if let Some(path) = cli.path {
                commands::run::run_pipeline(&path, false)?;
            } else {
                println!("kodex: no path specified. Use --help for usage.");
            }
        }
    }
    Ok(())
}

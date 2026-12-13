use std::io::{BufRead, BufReader, Write};
use std::path::Path;

/// Start MCP stdio server. Connects to actor (starts it if needed).
/// The graph_path argument is unused — actor always uses ~/.kodex/kodex.db.
pub fn serve(_graph_path: &Path) -> super::Outcome {
    // Ensure actor is running
    if let Err(e) = kodex::actor::ensure_running() {
        return Err(super::failed(format!("Failed to start actor: {e}")));
    }

    // Get CWD for project context
    let cwd = std::env::current_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .to_string_lossy()
        .to_string();

    // Proxy: stdin → actor here; the link writes to the actor on one
    // thread and relays its responses to stdout on another.
    let (out, requests) = std::sync::mpsc::channel();
    let link = std::sync::Arc::new(ActorLink::new(out));
    let writer_link = link.clone();
    std::thread::spawn(move || writer_link.write_requests(requests));
    let reader_link = link.clone();
    std::thread::spawn(move || reader_link.relay_responses());

    // Main thread: stdin → actor (inject project_dir)
    // Intercept MCP protocol messages (initialize, tools/list) locally
    let stdin = std::io::stdin();
    let mut line = String::new();
    loop {
        line.clear();
        match stdin.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                // Check if this is an MCP protocol message we handle locally
                if let Some(response) = handle_mcp_protocol(trimmed) {
                    if !response.is_empty() {
                        emit(&response);
                    }
                    continue;
                }
                // Rewrite tools/call → direct method call for actor
                let forwarded = rewrite_tools_call(trimmed);
                link.send(inject_project_dir(&forwarded, &cwd));
            }
            Err(_) => break,
        }
    }
    // A client that closes stdin may still read the answers to what it sent.
    link.wait_answered();
    Ok(())
}

/// The connection to the actor, which outlives any one actor: when an actor
/// exits (idle timeout, or its executable was replaced) the link connects to
/// a fresh one and resends every request the old one did not start.
struct ActorLink {
    state: std::sync::Mutex<LinkState>,
    request_sent: std::sync::Condvar,
    all_answered: std::sync::Condvar,
}

struct LinkState {
    /// Requests forwarded and not yet answered on stdout, in send order.
    pending: Vec<Pending>,
    /// To `write_requests`, sent under this lock so its order matches
    /// `pending`: a request is resent on a new connection or written to it,
    /// never both.
    out: std::sync::mpsc::Sender<Outgoing>,
}

struct Pending {
    id: String,
    line: String,
    /// The connection it may have reached: set before it is written there,
    /// cleared if that write fails.
    sent_on: Option<u64>,
}

/// What `write_requests` writes. No lock is held, and the relay thread
/// never writes, so a blocked write cannot stop responses being read.
enum Outgoing {
    Request(Option<String>, String),
    /// A new connection and the requests pending when it was made.
    Connected(u64, std::os::unix::net::UnixStream, Vec<(String, String)>),
}

impl ActorLink {
    fn new(out: std::sync::mpsc::Sender<Outgoing>) -> Self {
        ActorLink {
            state: std::sync::Mutex::new(LinkState {
                pending: Vec::new(),
                out,
            }),
            request_sent: std::sync::Condvar::new(),
            all_answered: std::sync::Condvar::new(),
        }
    }

    /// Block until every forwarded request is answered.
    fn wait_answered(&self) {
        let mut st = self.state.lock().unwrap();
        while !st.pending.is_empty() {
            st = self.all_answered.wait(st).unwrap();
        }
    }

    /// Forward one request. With no live connection it stays pending and
    /// goes out when the relay thread reconnects.
    fn send(&self, line: String) {
        let mut st = self.state.lock().unwrap();
        let id = json_id(&line);
        if let Some(id) = &id {
            st.pending.push(Pending {
                id: id.clone(),
                line: line.clone(),
                sent_on: None,
            });
        }
        let _ = st.out.send(Outgoing::Request(id, line));
        self.request_sent.notify_all();
    }

    /// Write requests to the current actor connection. After a failed write
    /// it writes nothing more there; the relay sees the actor close it, and
    /// reads the answers already sent first.
    fn write_requests(&self, requests: std::sync::mpsc::Receiver<Outgoing>) {
        let mut conn: Option<(u64, std::os::unix::net::UnixStream)> = None;
        for msg in requests {
            let lines = match msg {
                Outgoing::Request(id, line) => vec![(id, line)],
                Outgoing::Connected(n, w, resend) => {
                    conn = Some((n, w));
                    resend.into_iter().map(|(id, l)| (Some(id), l)).collect()
                }
            };
            for (id, line) in lines {
                let Some((n, w)) = conn.as_mut() else { break };
                let n = *n;
                self.set_sent_on(id.as_deref(), |_| Some(n));
                if writeln!(w, "{line}").and_then(|_| w.flush()).is_err() {
                    self.set_sent_on(id.as_deref(), |was| was.filter(|&c| c != n));
                    conn = None;
                }
            }
        }
    }

    /// Update a pending request's `sent_on`.
    fn set_sent_on(&self, id: Option<&str>, update: impl FnOnce(Option<u64>) -> Option<u64>) {
        let Some(id) = id else { return };
        let mut st = self.state.lock().unwrap();
        if let Some(p) = st.pending.iter_mut().find(|p| p.id == id) {
            p.sent_on = update(p.sent_on);
        }
    }

    /// Relay actor responses to stdout, reconnecting whenever the actor goes.
    fn relay_responses(&self) {
        let mut conn = 0u64;
        loop {
            conn += 1;
            let reader = self.reconnect(conn);
            let mut refused = false;
            for line in reader.lines() {
                let Ok(l) = line else { break };
                // Only whole messages go on: a line that is not JSON is the
                // part of an answer written before the actor's write timed
                // out, and the connection ends there.
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(&l) else {
                    continue;
                };
                // An exiting actor refuses a request and closes; it started
                // nothing from there on, so all that is pending is resent.
                if kodex::actor::not_started(&msg) {
                    refused = true;
                    continue;
                }
                let id = msg.get("id").map(|id| id.to_string());
                if self.awaits(id.as_deref()) {
                    emit(&wrap_actor_response(&l));
                    self.settle(id.as_slice());
                }
            }
            if !refused {
                self.abandon_in_flight(conn);
            }
        }
    }

    /// After a connection is lost without a refusal: its oldest unanswered
    /// request may be the one the actor was handling (it handles them in
    /// order), so it is answered with an error instead of being resent.
    fn abandon_in_flight(&self, conn: u64) {
        let id = {
            let st = self.state.lock().unwrap();
            st.pending
                .iter()
                .find(|p| p.sent_on == Some(conn))
                .map(|p| p.id.clone())
        };
        if let Some(id) = id {
            emit(&format!(
                r#"{{"jsonrpc":"2.0","error":{{"code":-32000,"message":"the kodex actor exited while handling this request; it may or may not have been applied"}},"id":{id}}}"#
            ));
            self.settle(&[id]);
        }
    }

    /// Connect to an actor and resend what is pending. If no actor can be
    /// reached, answer the pending requests with an error and wait for the
    /// next request before trying again.
    fn reconnect(&self, conn: u64) -> BufReader<std::os::unix::net::UnixStream> {
        loop {
            let served = kodex::actor::connect_served().and_then(|(s, _)| Ok((s.try_clone()?, s)));
            match served {
                Ok((writer, stream)) => {
                    let st = self.state.lock().unwrap();
                    let resend = st
                        .pending
                        .iter()
                        .map(|p| (p.id.clone(), p.line.clone()))
                        .collect();
                    let _ = st.out.send(Outgoing::Connected(conn, writer, resend));
                    return BufReader::new(stream);
                }
                Err(e) => {
                    eprintln!("[kodex-serve] {e}");
                    let ids: Vec<String> = {
                        let st = self.state.lock().unwrap();
                        st.pending.iter().map(|p| p.id.clone()).collect()
                    };
                    for id in &ids {
                        emit(&format!(
                            r#"{{"jsonrpc":"2.0","error":{{"code":-32000,"message":"kodex actor unavailable"}},"id":{id}}}"#
                        ));
                    }
                    self.settle(&ids);
                    let mut st = self.state.lock().unwrap();
                    while st.pending.is_empty() {
                        st = self.request_sent.wait(st).unwrap();
                    }
                }
            }
        }
    }

    /// Whether a response answers a pending request; false for a duplicate
    /// answer to a request that was already answered.
    fn awaits(&self, id: Option<&str>) -> bool {
        let Some(id) = id else {
            return true;
        };
        id == "null"
            || self
                .state
                .lock()
                .unwrap()
                .pending
                .iter()
                .any(|p| p.id == id)
    }

    /// Drop requests from pending once their answers are on stdout.
    fn settle(&self, ids: &[String]) {
        let mut st = self.state.lock().unwrap();
        for id in ids {
            if let Some(i) = st.pending.iter().position(|p| p.id == *id) {
                st.pending.remove(i);
            }
        }
        if st.pending.is_empty() {
            self.all_answered.notify_all();
        }
    }
}

/// Write one message to the client. Once stdout is gone nothing can be
/// answered, so serve ends rather than wait on answers nobody reads.
fn emit(line: &str) {
    let mut out = std::io::stdout().lock();
    if writeln!(out, "{line}").and_then(|_| out.flush()).is_err() {
        std::process::exit(0);
    }
}

/// The `id` of a JSON-RPC message, serialized, if it has one.
fn json_id(line: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    v.get("id").map(|id| id.to_string())
}

/// Handle MCP protocol messages locally (initialize, tools/list, notifications).
/// Returns Some(response) if handled, None if should be forwarded to actor.
fn handle_mcp_protocol(input: &str) -> Option<String> {
    let req: serde_json::Value = serde_json::from_str(input).ok()?;
    let method = req.get("method")?.as_str()?;
    let id = req.get("id").cloned();

    match method {
        "initialize" => {
            let result = serde_json::json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "kodex",
                    "version": env!("CARGO_PKG_VERSION")
                }
            });
            Some(format_response(&id, &result))
        }
        "notifications/initialized" | "notifications/cancelled" => {
            // Notifications: no response, don't forward to actor
            Some(String::new())
        }
        "tools/list" => {
            let result = serde_json::json!({ "tools": mcp_tool_definitions() });
            Some(format_response(&id, &result))
        }
        "tools/call" => None, // Handled by rewrite_tools_call in main loop
        _ => None,
    }
}

fn format_response(id: &Option<serde_json::Value>, result: &serde_json::Value) -> String {
    let id_val = id.as_ref().cloned().unwrap_or(serde_json::Value::Null);
    format!(
        r#"{{"jsonrpc":"2.0","result":{},"id":{}}}"#,
        serde_json::to_string(result).unwrap_or_default(),
        serde_json::to_string(&id_val).unwrap_or_default(),
    )
}

fn mcp_tool_definitions() -> Vec<serde_json::Value> {
    vec![
        tool_def(
            "learn",
            "Store or reinforce knowledge. Save when discovering a non-obvious pattern, fixing a tricky bug, or making a design decision; skip if the compiler/linter would catch it. Save policy by type:\n  - bug_pattern: fix is non-obvious AND likely to recur (skip one-off compiler errors)\n  - convention: project-wide rule a newcomer wouldn't infer from the code\n  - decision: a chosen approach with rationale that future readers need to understand the code\n  - architecture: cross-module structure that isn't visible in any single file\n  - lesson: outcome of a failed approach worth remembering\n  - tech_debt: known shortcut with explicit owner/condition for cleanup\n  - performance: measured optimization (skip speculative ones)\nPass context_uuid for chain of thought. Pass supersedes=<old_uuid> when this entry replaces an obsolete one — old entry is auto-obsoleted and back-references are written. Response includes merge_candidates if a similar entry exists.",
            &[
                ("title", "string", true),
                ("description", "string", true),
                ("type", "string", false),
                ("uuid", "string", false),
                ("context_uuid", "string", false),
                ("related_nodes", "array", false),
                ("tags", "array", false),
                ("supersedes", "string", false),
            ],
        ),
        tool_def(
            "recall",
            "Keyword search on title/description/tags. Best for exact identifiers (function/module names). For task-context retrieval prefer recall_for_task.",
            &[("query", "string", true), ("type", "string", false)],
        ),
        tool_def(
            "recall_for_task",
            "Ranked knowledge retrieval for current task. Prefer this over recall for natural-language queries. Optional `type` filters by knowledge type (e.g. bug_pattern, tech_debt).",
            &[
                ("question", "string", false),
                ("touched_files", "array", false),
                ("node_uuids", "array", false),
                ("max_items", "number", false),
                ("type", "string", false),
            ],
        ),
        tool_def(
            "recall_for_diff",
            "Recall knowledge relevant to a git diff. Pass `auto=true` to have the actor run `git diff <base_ref>` (default `HEAD`) in the project working tree and use that — saves the caller from pre-fetching diff output. Falls back to the supplied `diff` if git fails.",
            &[
                ("diff", "string", false),
                ("max_items", "number", false),
                ("auto", "boolean", false),
                ("base_ref", "string", false),
            ],
        ),
        tool_def(
            "get_task_context",
            "Full briefing with recommendations, warnings, conflicts.",
            &[
                ("question", "string", false),
                ("touched_files", "array", false),
                ("max_items", "number", false),
                ("format", "string", false),
                ("task_type", "string", false),
            ],
        ),
        tool_def(
            "knowledge_context",
            "All knowledge for session bootstrap. Set `inline_top_k=N` to inline full descriptions of the N highest-priority entries (saves a follow-up `recall` round-trip).",
            &[
                ("max_items", "number", false),
                ("inline_top_k", "number", false),
            ],
        ),
        tool_def(
            "query_graph",
            "BFS search over the code graph. Filters: `source_pattern` (limit to a path substring), `community` (limit to one community id), `exclude_hubs` (true → skip BFS expansion through degree>50 nodes; or pass a number for a custom threshold) — use these to cut noise from generic hubs like ok()/len(). Vague natural-language `question` paired with a precise `source_pattern` is fine — when fuzzy scoring finds nothing in scope, the tool falls back to seeding with the highest-degree nodes that pass the filter. Output formats: `text` (default, human-readable, each NODE line includes `c=N` community + `deg=N` so you can pick a follow-up community filter), `json` (structured `{nodes:[{id,label,source_file,source_location,community,degree,fan_in}], edges:[{source,target,relation,confidence}]}` for programmatic iteration), or `mermaid` (flowchart).",
            &[
                ("question", "string", true),
                ("depth", "number", false),
                ("token_budget", "number", false),
                ("format", "string", false),
                ("source_pattern", "string", false),
                ("community", "number", false),
                ("exclude_hubs", "boolean", false),
            ],
        ),
        tool_def(
            "get_node",
            "Get node details by label. Returns the top-N scored matches (default 3) with source_file, source_location, community, and degree — useful for disambiguating overloaded names. Set `top_n=1` for a single best match. Use `source_pattern` to scope to one repo (e.g. `pvxs/` vs `pva-rs/`) when the same identifier exists in both. Pass `expand=<relation>` (e.g. `contains`, `calls`) to also list the top candidate's outgoing neighbors via that relation, sorted by degree — use this to enumerate API surface (e.g. all methods of a class) without grep. When expanding, the candidate with the most matching outgoing edges is auto-selected (returned as `members_source`), so a file-level hub beats an empty stub class.",
            &[
                ("label", "string", true),
                ("top_n", "number", false),
                ("source_pattern", "string", false),
                ("expand", "string", false),
                ("expand_top_n", "number", false),
            ],
        ),
        tool_def(
            "find_callers",
            "Reverse call graph — who calls this function? Traverses incoming `calls` edges from the matched node. `depth=1` returns direct callers only; `depth=N` includes transitive callers up to N hops away (default 3). `top_n` controls how many fuzzy-matched candidates to use as seeds (default 1 — use a higher value only when the label is ambiguous across files). `source_pattern` limits results to one file/module path substring. Each result includes `label`, `source_file`, `call_location` (the line where the call appears), and `depth`.",
            &[
                ("label", "string", true),
                ("depth", "number", false),
                ("top_n", "number", false),
                ("source_pattern", "string", false),
            ],
        ),
        tool_def(
            "find_callees",
            "Forward call graph — what does this function call? Traverses outgoing `calls` edges from the matched node. `depth=1` returns direct callees only; `depth=N` includes transitive callees up to N hops away (default 3). `top_n` controls how many fuzzy-matched candidates to use as seeds (default 1 — use a higher value only when the label is ambiguous across files). `source_pattern` limits results to one file/module path substring. Each result includes `label`, `source_file`, `call_location` (the line where the call is made), and `depth`.",
            &[
                ("label", "string", true),
                ("depth", "number", false),
                ("top_n", "number", false),
                ("source_pattern", "string", false),
            ],
        ),
        tool_def(
            "trace_call_path",
            "Find a call path between two functions. BFS forward from `from` through `calls` edges until `to` is reached. Uses a global visited set (prevents cycles), so returns one path per destination node — in graphs with multiple routes, the first BFS-discovered path is returned. Returns up to 20 paths as `from() → middle() → to()` chains, shortest first. Each path includes per-step `source_file` and `source_location`. `max_depth` bounds the search (default 8).",
            &[
                ("from", "string", true),
                ("to", "string", true),
                ("max_depth", "number", false),
            ],
        ),
        tool_def(
            "detect_cycles",
            "Find circular dependencies using Tarjan's SCC algorithm. Detects groups of functions/modules that call each other in a cycle. `relations` defaults to `[\"calls\", \"imports\"]` — pass a single-element array to restrict to just one relation type. `source_pattern` scopes the search to one file/module path substring. Each cycle is returned with a `summary` (A ↔ B ↔ C) and per-node `source_file`.",
            &[
                ("source_pattern", "string", false),
                ("relations", "array", false),
            ],
        ),
        tool_def(
            "god_nodes",
            "Most-connected entities. Filter to a domain with `pattern` (label substring), `source_pattern` (file path substring), or `min_degree` to skip generic hubs like ok()/len().",
            &[
                ("top_n", "number", false),
                ("pattern", "string", false),
                ("source_pattern", "string", false),
                ("min_degree", "number", false),
            ],
        ),
        tool_def(
            "compare_graphs",
            "**API parity / port-completeness check between two codebases.** Use this FIRST when working on porting, reimplementation, or feature parity — it surfaces which symbols exist in `left_pattern` files but have no normalized match in `right_pattern` files. Saves you from grep + manual diffing across upstream sources. Labels are normalized (camelCase ↔ snake_case ↔ scope qualifiers collapse) so naming-convention drift across languages doesn't generate false gaps. File-level / module hubs (e.g. `data`, `pvxs`, `evhelper`) are skipped by default — set `skip_file_nodes=false` to include them. Narrow with `pattern` (label substring, e.g. `pattern=\"connect\"` for connection-related gaps) or `min_degree`. Set `with_signature=true` to inline a few lines around each gap's source location (signature + preceding doc comment) so you can verify whether a gap is truly missing or just renamed/reshaped, without re-grepping the upstream. Pass `public_pattern` (e.g. `\"/include/\"`, `\"src/pvxs/\"`) to promote gaps in public-API headers above internal symbols — this typically cuts noise from internal scheduler/util functions by a large margin; `public_only=true` drops internals entirely. **Note on `semantic_embedding=true`**: this is a candidate **pre-filter**, not an equivalence judge — it returns top-K right-side labels by cosine, but YOU (the LLM caller) make the final equivalence call by reading the inlined signature + docstring. For small gap counts (tens) the lexical pass + your own semantic reasoning over `with_signature` output usually outperforms cosine — use `semantic_embedding` only when scale (hundreds of gaps) makes context-budget for direct LLM judgment expensive. Recommended workflow: (1) `compare_graphs` with `with_signature=true` and `public_pattern` to find API-stable gaps with context → (2) read signatures, decide equivalence with your own semantic reasoning → (3) `get_node` for disambiguation when needed → (4) `query_graph` with `source_pattern` to trace callers.",
            &[
                ("left_pattern", "string", true),
                ("right_pattern", "string", true),
                ("file_type", "string", false),
                ("min_norm_len", "number", false),
                ("top_n", "number", false),
                ("pattern", "string", false),
                ("min_degree", "number", false),
                ("skip_file_nodes", "boolean", false),
                ("with_signature", "boolean", false),
                ("signature_lines_above", "number", false),
                ("signature_lines_below", "number", false),
                ("signature_max_top", "number", false),
                ("public_pattern", "string", false),
                ("public_only", "boolean", false),
                ("internal_weight", "number", false),
                ("semantic_threshold", "number", false),
                ("semantic_top_per_gap", "number", false),
                ("compose_priority", "boolean", false),
                ("semantic_embedding", "boolean", false),
                ("embedding_threshold", "number", false),
                ("embedding_top_per_gap", "number", false),
            ],
        ),
        tool_def(
            "semantic_search",
            "Natural-language → top-K matching code chunks via cosine over BGE-small embeddings (model id `BGE-small-en-v1.5/chunk-v1`, written by `kodex embed`). Use when grep / `query_graph` falls short — e.g. \"where do we throttle outgoing requests\" or \"the place that re-indexes on file change\". Each hit returns `file_path`, `start_line`, `end_line`, full `content`, optional `language`, optional `node_id` (when the chunk maps to a graph node), and `attached_knowledge` (linked bug_pattern / decision / convention entries). Filter with `path_substring` (plain substring match against the chunk's file_path, NOT a glob) or `language` (e.g. `rust`, `python`). `top_k` is clamped to [1, 500]; the response includes `truncated: true` when the requested value was capped. Requires kodex built with `--features embeddings` AND `kodex embed` to have been run after `kodex run`. Set `link_knowledge=false` to skip the knowledge join when only raw retrieval is wanted.",
            &[
                ("query", "string", true),
                ("top_k", "number", false),
                ("path_substring", "string", false),
                ("language", "string", false),
                ("link_knowledge", "boolean", false),
            ],
        ),
        tool_def(
            "analyze_change",
            "Diff-aware change-impact briefing. One call combines `recall_for_diff` (relevant knowledge memories), per-file `co_changes` (architectural blast radius from git history), and the diff summary. Use after editing a file or before reviewing a PR — surfaces \"what should I also look at\" without N+1 round-trips. `auto=true` runs `git diff <base_ref>` (default HEAD) in the project working tree; otherwise pass `diff` directly. Tunable: `co_change_max_files` (per-file cap, default 5), `co_change_top_n` (top files per group, default 8), `co_change_commit_limit` (history depth, default 200), `max_items` (knowledge cap, default 10).",
            &[
                ("diff", "string", false),
                ("auto", "boolean", false),
                ("base_ref", "string", false),
                ("max_items", "number", false),
                ("co_change_max_files", "number", false),
                ("co_change_top_n", "number", false),
                ("co_change_commit_limit", "number", false),
            ],
        ),
        tool_def(
            "detect_renames",
            "Find knowledge links whose target node has vanished (typically because the function was renamed, the file was moved, or the method was extracted). Returns orphaned links with ranked replacement candidates: same-file token-Jaccard matches first, plus body-hash equality (cross-file move). Use after a refactor to migrate stale knowledge before it gets silently disconnected. Tunable: `min_confidence` (default 0.3), `candidates_per_orphan` (default 3), `source_pattern` (limit scan to one path substring).",
            &[
                ("top_n", "number", false),
                ("candidates_per_orphan", "number", false),
                ("min_confidence", "number", false),
                ("source_pattern", "string", false),
            ],
        ),
        tool_def(
            "co_changes",
            "Find files that frequently co-change with a target file in git history. Reveals architectural seams that aren't visible in the static graph — when X is touched, Y typically needs review too. Scans the last `commit_limit` commits (default 200) and returns top files ranked by co-change count + weight (=co_commits / target_commits). Use after editing a file to surface hidden coupling, or to evaluate the blast radius of a planned change.",
            &[
                ("file", "string", true),
                ("commit_limit", "number", false),
                ("top_n", "number", false),
                ("min_weight", "number", false),
            ],
        ),
        tool_def(
            "list_communities",
            "Enumerate code communities (Louvain clusters) with top high-degree symbols and dominant source files. Use this first to pick a useful `community=N` value for `query_graph`. Defaults: top 3 symbols + 3 files per community, min size 3, return up to 20 communities.",
            &[
                ("top_per_community", "number", false),
                ("min_size", "number", false),
                ("limit", "number", false),
            ],
        ),
        tool_def("graph_stats", "Node/edge/community counts.", &[]),
        tool_def(
            "forget",
            "Delete knowledge.",
            &[
                ("title", "string", false),
                ("type", "string", false),
                ("project", "string", false),
                ("below_confidence", "number", false),
            ],
        ),
        tool_def(
            "update_knowledge",
            "Update knowledge fields.",
            &[
                ("uuid", "string", true),
                ("status", "string", false),
                ("scope", "string", false),
                ("applies_when", "string", false),
                ("superseded_by", "string", false),
                ("validate", "boolean", false),
            ],
        ),
        tool_def(
            "validate_knowledge",
            "Mark knowledge as validated.",
            &[("uuid", "string", true), ("note", "string", false)],
        ),
        tool_def(
            "mark_obsolete",
            "Mark knowledge as obsolete. Pass `uuids` (array) instead of `uuid` to obsolete several at once.",
            &[
                ("uuid", "string", false),
                ("uuids", "array", false),
                ("reason", "string", false),
            ],
        ),
        tool_def(
            "link_knowledge",
            "Connect knowledge to knowledge.",
            &[
                ("source_uuid", "string", true),
                ("target_uuid", "string", true),
                ("relation", "string", false),
                ("bidirectional", "boolean", false),
            ],
        ),
        tool_def(
            "link_knowledge_to_nodes",
            "Connect knowledge to code nodes.",
            &[
                ("uuid", "string", true),
                ("node_uuids", "array", true),
                ("relation", "string", false),
            ],
        ),
        tool_def(
            "thought_chain",
            "Trace reasoning chain from a knowledge entry.",
            &[("uuid", "string", true), ("format", "string", false)],
        ),
        tool_def(
            "knowledge_graph",
            "BFS traversal of knowledge graph.",
            &[
                ("uuid", "string", false),
                ("depth", "number", false),
                ("format", "string", false),
            ],
        ),
        tool_def(
            "detect_stale",
            "Find stale knowledge.",
            &[("detailed", "boolean", false)],
        ),
        tool_def(
            "find_duplicates",
            "Find similar knowledge.",
            &[("threshold", "number", false)],
        ),
        tool_def(
            "merge_knowledge",
            "Merge duplicate entries. Pass `merges: [{keep_uuid, absorb_uuid}, ...]` to merge several pairs in one call.",
            &[
                ("keep_uuid", "string", false),
                ("absorb_uuid", "string", false),
                ("merges", "array", false),
            ],
        ),
        tool_def("detect_conflicts", "Find conflicting knowledge.", &[]),
        tool_def("knowledge_health", "Knowledge base health metrics.", &[]),
        tool_def(
            "reason",
            "Graph reasoning: confidence propagation.",
            &[("uuids", "array", true), ("depth", "number", false)],
        ),
        tool_def("get_review_queue", "Get pending review items.", &[]),
        tool_def(
            "refresh_review_queue",
            "Auto-enqueue stale/conflict/duplicate items.",
            &[],
        ),
        tool_def(
            "complete_review",
            "Mark review item as done.",
            &[("uuid", "string", true)],
        ),
        tool_def(
            "save_insight",
            "Link nodes with a named pattern.",
            &[
                ("label", "string", true),
                ("description", "string", false),
                ("nodes", "array", true),
                ("pattern", "string", false),
            ],
        ),
        tool_def(
            "save_note",
            "Free-text memo.",
            &[
                ("title", "string", true),
                ("content", "string", true),
                ("related_nodes", "array", false),
            ],
        ),
        tool_def(
            "add_edge",
            "Add relationship between nodes.",
            &[
                ("source", "string", true),
                ("target", "string", true),
                ("relation", "string", false),
                ("description", "string", false),
            ],
        ),
    ]
}

fn tool_def(name: &str, desc: &str, params: &[(&str, &str, bool)]) -> serde_json::Value {
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    for &(pname, ptype, req) in params {
        properties.insert(pname.to_string(), serde_json::json!({ "type": ptype }));
        if req {
            required.push(serde_json::Value::String(pname.to_string()));
        }
    }
    serde_json::json!({
        "name": name,
        "description": desc,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
        }
    })
}

/// Rewrite MCP tools/call into direct JSON-RPC method call for actor.
fn rewrite_tools_call(input: &str) -> String {
    let req: serde_json::Value = match serde_json::from_str(input) {
        Ok(v) => v,
        Err(_) => return input.to_string(),
    };
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    if method != "tools/call" {
        return input.to_string();
    }
    let params = match req.get("params") {
        Some(p) => p,
        None => return input.to_string(),
    };
    let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or(serde_json::json!({}));
    let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
    let rewritten = serde_json::json!({
        "jsonrpc": "2.0",
        "method": tool_name,
        "params": arguments,
        "id": id,
    });
    serde_json::to_string(&rewritten).unwrap_or_else(|_| input.to_string())
}

/// Wrap actor JSON-RPC response in MCP tools/call content format.
fn wrap_actor_response(line: &str) -> String {
    let resp: serde_json::Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(_) => return line.to_string(),
    };
    let id = resp.get("id").cloned().unwrap_or(serde_json::Value::Null);
    // Check if this looks like a raw actor response (has "result" but not MCP "content" format)
    if let Some(result) = resp.get("result") {
        if result.get("content").is_none() {
            let text = serde_json::to_string(result).unwrap_or_default();
            let mcp_result = serde_json::json!({
                "content": [{"type": "text", "text": text}],
            });
            return format!(
                r#"{{"jsonrpc":"2.0","result":{},"id":{}}}"#,
                serde_json::to_string(&mcp_result).unwrap_or_default(),
                serde_json::to_string(&id).unwrap_or_default(),
            );
        }
    }
    line.to_string()
}

/// Inject project_dir into JSON-RPC params so actor knows which db to use.
fn inject_project_dir(input: &str, cwd: &str) -> String {
    let mut req: serde_json::Value = match serde_json::from_str(input) {
        Ok(v) => v,
        Err(_) => return input.to_string(),
    };

    if let Some(obj) = req.as_object_mut() {
        let params = obj.entry("params").or_insert_with(|| serde_json::json!({}));
        if let Some(p) = params.as_object_mut() {
            p.entry("project_dir")
                .or_insert_with(|| serde_json::json!(cwd));
        }
    }

    serde_json::to_string(&req).unwrap_or_else(|_| input.to_string())
}

//! The actor handover when the executable is replaced, driven through real
//! `kodex` processes in a sandboxed HOME.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// A HOME with its own copy of the binary, so replacing it does not touch
/// the build output other tests run.
struct Sandbox {
    home: tempfile::TempDir,
    pids: std::cell::RefCell<Vec<u32>>,
}

impl Sandbox {
    fn new() -> Self {
        let home = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(home.path().join("bin")).unwrap();
        std::fs::copy(env!("CARGO_BIN_EXE_kodex"), home.path().join("bin/kodex")).unwrap();
        let db = home.path().join(".kodex/kodex.db");
        kodex::storage::write(&db, kodex::storage::Scope::All, |_| {
            Ok(kodex::storage::Txn::Commit(()))
        })
        .unwrap();
        Sandbox {
            home,
            pids: Default::default(),
        }
    }

    fn exe(&self) -> PathBuf {
        self.home.path().join("bin/kodex")
    }

    fn sock(&self) -> PathBuf {
        self.home.path().join(".kodex/kodex.sock")
    }

    /// What `cargo install` does: a new file renamed over the old name.
    fn replace_exe(&self) {
        let staged = self.home.path().join("bin/kodex.new");
        std::fs::copy(env!("CARGO_BIN_EXE_kodex"), &staged).unwrap();
        std::fs::rename(&staged, self.exe()).unwrap();
    }

    fn kodex(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(self.exe());
        cmd.args(args).env("HOME", self.home.path());
        cmd
    }

    fn import(&self) -> std::process::Output {
        self.kodex(&["import"]).output().unwrap()
    }

    fn actor_pid(&self) -> u32 {
        let pid = std::fs::read_to_string(self.home.path().join(".kodex/kodex.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        self.pids.borrow_mut().push(pid);
        pid
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        for pid in self.pids.borrow().iter() {
            let _ = Command::new("kill").arg(pid.to_string()).status();
        }
        // Also any actor a serve spawned that the test did not record.
        let exe = self.exe();
        for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            let argv0 = cmdline.split(|&b| b == 0).next().unwrap_or_default();
            if argv0 == exe.as_os_str().as_encoded_bytes() {
                let _ = Command::new("kill").arg(entry.file_name()).status();
            }
        }
    }
}

/// Whether a process has exited and been reaped (a zombie still has /proc).
fn gone_within(pid: u32, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if !Path::new(&format!("/proc/{pid}")).exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn assert_imported(out: &std::process::Output) {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("Claude memories: 0 added"),
        "stdout: {stdout}\nstderr: {stderr}"
    );
}

#[test]
fn cli_call_right_after_exe_replaced_gets_a_fresh_actor() {
    let sb = Sandbox::new();
    assert_imported(&sb.import());
    let old = sb.actor_pid();
    sb.replace_exe();
    assert_imported(&sb.import());
    assert_ne!(sb.actor_pid(), old);
    assert!(gone_within(old, Duration::from_secs(3)));
}

/// An actor of an older build: answers every request "Unknown method", as
/// one without the `version` method does, then exits after `lifetime`.
fn old_build_actor(sock: PathBuf, lifetime: Duration) -> std::thread::JoinHandle<Vec<String>> {
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let mut seen = Vec::new();
        let deadline = Instant::now() + lifetime;
        while Instant::now() < deadline {
            let Ok((stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            let mut writer = stream.try_clone().unwrap();
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                let method = req["method"].as_str().unwrap().to_string();
                let reply = serde_json::json!({"jsonrpc": "2.0", "id": req["id"],
                    "result": {"error": format!("Unknown method: {method}")}});
                seen.push(method);
                let _ = writeln!(writer, "{reply}");
            }
        }
        let _ = std::fs::remove_file(&sock);
        seen
    })
}

#[test]
fn cli_call_waits_out_an_actor_of_another_build() {
    let sb = Sandbox::new();
    let fake = old_build_actor(sb.sock(), Duration::from_millis(600));
    let out = sb.import();
    let seen = fake.join().unwrap();
    assert_imported(&out);
    sb.actor_pid();
    assert!(!seen.is_empty());
    assert!(seen.iter().all(|m| m == "version"), "{seen:?}");
}

/// `kodex serve` with its stdout read on a thread, one line per response.
struct Serve {
    child: Child,
    stdin: std::process::ChildStdin,
    lines: std::sync::mpsc::Receiver<String>,
}

impl Serve {
    fn start(sb: &Sandbox) -> Self {
        let mut child = sb
            .kodex(&["serve"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        Serve {
            child,
            stdin,
            lines,
        }
    }

    /// Call an actor method as an MCP tool and return the reply.
    fn call(&mut self, id: u64) -> serde_json::Value {
        self.tool(
            id,
            "graph_stats",
            serde_json::json!({}),
            Duration::from_secs(10),
        )
    }

    fn tool(
        &mut self,
        id: u64,
        name: &str,
        arguments: serde_json::Value,
        limit: Duration,
    ) -> serde_json::Value {
        let req = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}});
        writeln!(self.stdin, "{req}").unwrap();
        let line = self.lines.recv_timeout(limit).expect("serve answered");
        serde_json::from_str(&line).unwrap()
    }
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn assert_answered(reply: &serde_json::Value, id: u64) {
    assert_eq!(reply["id"], id, "{reply}");
    let text = reply["result"]["content"][0]["text"].as_str();
    assert!(text.is_some_and(|t| t.contains("\"nodes\"")), "{reply}");
}

#[test]
fn serve_reconnects_and_reaps_its_actor_after_exe_replaced() {
    let sb = Sandbox::new();
    let mut serve = Serve::start(&sb);
    assert_answered(&serve.call(1), 1);
    let old = sb.actor_pid();
    sb.replace_exe();
    // The old actor is serve's child: it must exit and be reaped.
    assert!(gone_within(old, Duration::from_secs(3)), "actor {old} left");
    assert_answered(&serve.call(2), 2);
    assert_ne!(sb.actor_pid(), old);
}

/// An actor of this build that answers `version`, takes the next request,
/// and exits: refusing it as not started if `refuse`, else unanswered, as
/// an actor killed while handling it would. Returns that request.
fn exiting_fake_actor(sb: &Sandbox, refuse: bool) -> std::thread::JoinHandle<String> {
    let listener = UnixListener::bind(sb.sock()).unwrap();
    let sock = sb.sock();
    std::thread::spawn(move || loop {
        let (stream, _) = listener.accept().unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut lines = BufReader::new(stream).lines();
        let Some(Ok(hello)) = lines.next() else {
            continue;
        };
        let hello: serde_json::Value = serde_json::from_str(&hello).unwrap();
        let reply = serde_json::json!({"jsonrpc": "2.0", "id": hello["id"],
            "result": {"version": env!("CARGO_PKG_VERSION")}});
        writeln!(writer, "{reply}").unwrap();
        let request = lines.next().unwrap().unwrap();
        if refuse {
            let id = serde_json::from_str::<serde_json::Value>(&request).unwrap()["id"].clone();
            let reply = serde_json::json!({"jsonrpc": "2.0", "id": id,
                "error": {"code": kodex::actor::NOT_STARTED, "message": "exiting"}});
            writeln!(writer, "{reply}").unwrap();
        }
        std::fs::remove_file(&sock).unwrap();
        return request;
    })
}

#[test]
fn serve_resends_a_request_the_exiting_actor_refused() {
    let sb = Sandbox::new();
    let fake = exiting_fake_actor(&sb, true);
    let mut serve = Serve::start(&sb);
    let reply = serve.call(7);
    assert!(fake.join().unwrap().contains("\"graph_stats\""));
    assert_answered(&reply, 7);
    sb.actor_pid();
}

#[test]
fn serve_does_not_resend_a_request_the_actor_may_have_applied() {
    let sb = Sandbox::new();
    let fake = exiting_fake_actor(&sb, false);
    let mut serve = Serve::start(&sb);
    let reply = serve.call(7);
    assert!(fake.join().unwrap().contains("\"graph_stats\""));
    assert_eq!(reply["id"], 7);
    let msg = reply["error"]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("may or may not have been applied"), "{reply}");
}

#[test]
fn cli_call_resends_a_request_the_exiting_actor_refused() {
    let sb = Sandbox::new();
    let fake = exiting_fake_actor(&sb, true);
    let out = sb.import();
    assert!(fake.join().unwrap().contains("\"import_memories\""));
    assert_imported(&out);
    sb.actor_pid();
}

#[test]
fn cli_call_does_not_resend_a_request_the_actor_may_have_applied() {
    let sb = Sandbox::new();
    let fake = exiting_fake_actor(&sb, false);
    let out = sb.import();
    assert!(fake.join().unwrap().contains("\"import_memories\""));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("may or may not have been applied"),
        "{stderr}"
    );
    assert!(!out.status.success(), "a failed import exited 0");
}

#[test]
fn import_without_a_db_exits_non_zero() {
    let sb = Sandbox::new();
    std::fs::remove_file(sb.home.path().join(".kodex/kodex.db")).unwrap();
    let out = sb.import();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("No kodex.db found"), "{stderr}");
    assert!(!out.status.success(), "a failed import exited 0");
}

#[test]
fn serve_started_beside_a_running_actor_respawns_after_exe_replaced() {
    let sb = Sandbox::new();
    // An actor is already up, so serve itself spawns nothing at start.
    assert_imported(&sb.import());
    let old = sb.actor_pid();
    let mut serve = Serve::start(&sb);
    assert_answered(&serve.call(1), 1);
    sb.replace_exe();
    assert!(gone_within(old, Duration::from_secs(3)), "actor {old} left");
    assert_answered(&serve.call(2), 2);
    assert_ne!(sb.actor_pid(), old);
}

#[test]
fn repointed_symlink_install_gets_a_fresh_actor() {
    let sb = Sandbox::new();
    let bin = sb.home.path().join("bin");
    std::fs::rename(bin.join("kodex"), bin.join("kodex-1")).unwrap();
    std::os::unix::fs::symlink("kodex-1", bin.join("kodex")).unwrap();
    assert_imported(&sb.import());
    let old = sb.actor_pid();
    // An upgrade that installs a new file and repoints the link, leaving
    // the old file in place.
    std::fs::copy(env!("CARGO_BIN_EXE_kodex"), bin.join("kodex-2")).unwrap();
    std::os::unix::fs::symlink("kodex-2", bin.join("kodex.new")).unwrap();
    std::fs::rename(bin.join("kodex.new"), bin.join("kodex")).unwrap();
    assert!(gone_within(old, Duration::from_secs(3)), "actor {old} left");
    assert_imported(&sb.import());
    assert_ne!(sb.actor_pid(), old);
}

#[test]
fn cli_call_moves_on_when_the_actor_goes_between_version_and_request() {
    let sb = Sandbox::new();
    // Answers `version` as this build, but has stopped reading, so the
    // request write fails (EPIPE) as it does against an actor that exits
    // right after the handshake.
    let listener = UnixListener::bind(sb.sock()).unwrap();
    let sock = sb.sock();
    let fake = std::thread::spawn(move || loop {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap() == 0 {
            continue;
        }
        stream.shutdown(std::net::Shutdown::Read).unwrap();
        let reply = serde_json::json!({"jsonrpc": "2.0", "id": 1,
            "result": {"version": env!("CARGO_PKG_VERSION")}});
        writeln!(&stream, "{reply}").unwrap();
        std::fs::remove_file(&sock).unwrap();
        std::thread::sleep(Duration::from_secs(1));
        return line;
    });
    let out = sb.import();
    assert!(fake.join().unwrap().contains("\"version\""));
    assert_imported(&out);
    sb.actor_pid();
}

/// An actor that stays: it answers `version` with `hello` and any other
/// request as an import that changed nothing.
fn staying_fake_actor(sb: &Sandbox, hello: serde_json::Value) {
    let listener = UnixListener::bind(sb.sock()).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            let mut writer = stream.try_clone().unwrap();
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                let result = if req["method"] == "version" {
                    hello.clone()
                } else {
                    serde_json::json!({"added": 0, "updated": 0, "removed": 0, "unchanged": 0})
                };
                let reply =
                    serde_json::json!({"jsonrpc": "2.0", "id": req["id"], "result": result});
                let _ = writeln!(writer, "{reply}");
            }
        }
    });
}

#[test]
fn cli_call_falls_back_to_an_actor_of_another_version_that_stays() {
    let sb = Sandbox::new();
    // Of this install but another build, and its executable is never
    // replaced, so it never gives way.
    staying_fake_actor(&sb, serde_json::json!({"version": "0.0.1"}));
    let started = Instant::now();
    assert_imported(&sb.import());
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn cli_call_uses_another_installs_actor_without_waiting() {
    let sb = Sandbox::new();
    staying_fake_actor(
        &sb,
        serde_json::json!({"version": "0.0.1", "exe": "/elsewhere/bin/kodex"}),
    );
    let started = Instant::now();
    assert_imported(&sb.import());
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn serve_keeps_reading_while_a_large_request_is_being_written() {
    let sb = Sandbox::new();
    // A sequential actor: it answers request 2 with more than a socket
    // buffer holds and reads request 3 only after that write completes.
    let listener = UnixListener::bind(sb.sock()).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            let mut writer = stream.try_clone().unwrap();
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                let body = match req["id"].as_u64() {
                    Some(1) => {
                        std::thread::sleep(Duration::from_millis(300));
                        String::new()
                    }
                    Some(2) => "x".repeat(4 << 20),
                    _ => String::new(),
                };
                let reply = serde_json::json!({"jsonrpc": "2.0", "id": req["id"],
                    "result": {"nodes": 0, "body": body}});
                let _ = writeln!(writer, "{reply}");
            }
        }
    });
    let mut serve = Serve::start(&sb);
    for (id, arg) in [
        (1, String::new()),
        (2, String::new()),
        (3, "y".repeat(4 << 20)),
    ] {
        let req = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "graph_stats", "arguments": {"pad": arg}}});
        writeln!(serve.stdin, "{req}").unwrap();
    }
    let mut ids: Vec<u64> = (0..3)
        .map(|_| {
            let line = serve
                .lines
                .recv_timeout(Duration::from_secs(10))
                .expect("serve answered every request");
            serde_json::from_str::<serde_json::Value>(&line).unwrap()["id"]
                .as_u64()
                .unwrap()
        })
        .collect();
    ids.sort();
    assert_eq!(ids, [1, 2, 3]);
}

#[test]
fn serve_answers_what_it_forwarded_before_stdin_closed() {
    let sb = Sandbox::new();
    let mut child = sb
        .kodex(&["serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let req = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "graph_stats", "arguments": {}}});
    writeln!(stdin, "{req}").unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let reply: serde_json::Value =
        serde_json::from_str(stdout.lines().next().unwrap_or("null")).unwrap();
    assert_answered(&reply, 1);
    sb.actor_pid();
}

#[test]
fn recall_answers_while_a_write_holds_the_lock_and_still_counts_the_fetch() {
    let sb = Sandbox::new();
    let mut serve = Serve::start(&sb);
    let args = serde_json::json!({"title": "lockwait probe", "description": "probe entry"});
    serve.tool(1, "learn", args, Duration::from_secs(10));
    let db = sb.home.path().join(".kodex/kodex.db");
    let fetches = || -> i64 {
        rusqlite::Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT fetch_count FROM knowledge WHERE title = 'lockwait probe'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    let mut writer = rusqlite::Connection::open(&db).unwrap();
    let lock = writer
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let args = serde_json::json!({"query": "lockwait"});
    let reply = serve.tool(2, "recall", args, Duration::from_secs(3));
    assert!(reply.to_string().contains("lockwait probe"), "{reply}");
    drop(lock);
    let deadline = Instant::now() + Duration::from_secs(3);
    while fetches() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(fetches(), 1);
}

/// An actor that answers each request after `delay`, with `{"nodes": 0}`.
fn slow_fake_actor(sb: &Sandbox, delay: Duration) {
    let listener = UnixListener::bind(sb.sock()).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            std::thread::spawn(move || {
                let mut writer = stream.try_clone().unwrap();
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    std::thread::sleep(delay);
                    let reply = serde_json::json!({"jsonrpc": "2.0", "id": req["id"],
                        "result": {"nodes": 0}});
                    let _ = writeln!(writer, "{reply}");
                }
            });
        }
    });
}

#[test]
fn serve_exits_when_its_client_is_gone_with_a_request_pending() {
    let sb = Sandbox::new();
    slow_fake_actor(&sb, Duration::from_millis(300));
    let mut child = sb
        .kodex(&["serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let mut stdin = child.stdin.take().unwrap();
    let req = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "graph_stats", "arguments": {}}});
    writeln!(stdin, "{req}").unwrap();
    drop(stdin);
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let exited = child.try_wait().unwrap().is_some();
    let _ = child.kill();
    let _ = child.wait();
    assert!(exited, "serve kept running with nobody to answer");
}

#[test]
fn exe_replaced_with_its_mtime_kept_gets_a_fresh_actor() {
    let sb = Sandbox::new();
    assert_imported(&sb.import());
    let old = sb.actor_pid();
    // `cp -p`, `install -p` and store paths keep the mtime of the old file.
    let mtime = std::fs::metadata(sb.exe()).unwrap().modified().unwrap();
    let staged = sb.home.path().join("bin/kodex.new");
    std::fs::copy(env!("CARGO_BIN_EXE_kodex"), &staged).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&staged)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    std::fs::rename(&staged, sb.exe()).unwrap();
    assert!(gone_within(old, Duration::from_secs(3)), "actor {old} left");
    assert_imported(&sb.import());
    assert_ne!(sb.actor_pid(), old);
}

#[test]
fn second_actor_leaves_the_running_one_in_place() {
    let sb = Sandbox::new();
    assert_imported(&sb.import());
    let first = sb.actor_pid();
    // What a client does when a slow-starting actor has not listened yet.
    let mut second = sb.kodex(&["actor"]).stdin(Stdio::null()).spawn().unwrap();
    sb.pids.borrow_mut().push(second.id());
    let deadline = Instant::now() + Duration::from_secs(3);
    while second.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(second.try_wait().unwrap().is_some(), "second actor stayed");
    assert_imported(&sb.import());
    assert_eq!(sb.actor_pid(), first);
}

#[test]
fn actor_exits_only_after_the_fetch_counts_it_queued_land() {
    let sb = Sandbox::new();
    let mut serve = Serve::start(&sb);
    let args = serde_json::json!({"title": "exit probe", "description": "probe entry"});
    serve.tool(1, "learn", args, Duration::from_secs(10));
    let old = sb.actor_pid();
    let db = sb.home.path().join(".kodex/kodex.db");
    let mut writer = rusqlite::Connection::open(&db).unwrap();
    let lock = writer
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let args = serde_json::json!({"query": "exit probe"});
    serve.tool(2, "recall", args, Duration::from_secs(3));
    sb.replace_exe();
    std::thread::sleep(Duration::from_millis(500));
    drop(lock);
    assert!(gone_within(old, Duration::from_secs(5)), "actor {old} left");
    let fetches: i64 = writer
        .query_row(
            "SELECT fetch_count FROM knowledge WHERE title = 'exit probe'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fetches, 1);
}

#[test]
fn actor_whose_socket_file_was_removed_gives_way() {
    let sb = Sandbox::new();
    let mut serve = Serve::start(&sb);
    assert_answered(&serve.call(1), 1);
    let old = sb.actor_pid();
    // The connected serve keeps the old actor from idling out.
    std::fs::remove_file(sb.sock()).unwrap();
    assert_imported(&sb.import());
    assert_ne!(sb.actor_pid(), old);
    assert!(gone_within(old, Duration::from_secs(3)), "actor {old} left");
}

#[test]
fn exiting_actor_tells_an_idle_connection_it_started_nothing_more() {
    let sb = Sandbox::new();
    assert_imported(&sb.import());
    let old = sb.actor_pid();
    let mut idle = std::os::unix::net::UnixStream::connect(sb.sock()).unwrap();
    idle.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut reader = BufReader::new(idle.try_clone().unwrap());
    // Answered, so accepted: a connection still queued when the executable
    // is replaced is closed unaccepted instead.
    writeln!(
        idle,
        r#"{{"jsonrpc":"2.0","id":1,"method":"version","params":{{}}}}"#
    )
    .unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.contains("\"version\""), "{line:?}");
    sb.replace_exe();
    line.clear();
    reader.read_line(&mut line).unwrap();
    let msg: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
    assert!(kodex::actor::not_started(&msg), "{line:?}");
    // Serves before 0.13.6 pass a null-id message on to their client.
    assert!(!msg["id"].is_null(), "{line:?}");
    assert!(gone_within(old, Duration::from_secs(3)), "actor {old} left");
}

#[test]
fn actor_exits_even_when_a_client_stopped_reading() {
    let sb = Sandbox::new();
    assert_imported(&sb.import());
    let old = sb.actor_pid();
    // Requests sent and answers never read, until the actor blocks writing
    // one with the request still in progress.
    let flood = std::os::unix::net::UnixStream::connect(sb.sock()).unwrap();
    let mut writer = flood.try_clone().unwrap();
    std::thread::spawn(move || {
        let req = r#"{"jsonrpc":"2.0","id":1,"method":"version","params":{}}"#;
        for _ in 0..100_000 {
            if writeln!(writer, "{req}").is_err() {
                break;
            }
        }
    });
    std::thread::sleep(Duration::from_millis(500));
    sb.replace_exe();
    assert!(
        gone_within(old, Duration::from_secs(15)),
        "actor {old} left"
    );
    drop(flood);
}

#[test]
fn serve_drops_an_answer_the_actor_cut_off() {
    let sb = Sandbox::new();
    // Answers `version`, then writes half of the next answer and closes,
    // as an actor does when that write times out.
    let listener = UnixListener::bind(sb.sock()).unwrap();
    let sock = sb.sock();
    std::thread::spawn(move || loop {
        let (stream, _) = listener.accept().unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut lines = BufReader::new(stream).lines();
        let Some(Ok(hello)) = lines.next() else {
            continue;
        };
        let hello: serde_json::Value = serde_json::from_str(&hello).unwrap();
        let reply = serde_json::json!({"jsonrpc": "2.0", "id": hello["id"],
            "result": {"version": env!("CARGO_PKG_VERSION")}});
        writeln!(writer, "{reply}").unwrap();
        let request: serde_json::Value =
            serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        let answer = serde_json::json!({"jsonrpc": "2.0", "id": request["id"],
            "result": {"nodes": 0, "pad": "x".repeat(100)}})
        .to_string();
        write!(writer, "{}", &answer[..answer.len() / 2]).unwrap();
        std::fs::remove_file(&sock).unwrap();
        return;
    });
    let mut serve = Serve::start(&sb);
    let reply = serve.call(7);
    assert_eq!(reply["id"], 7, "{reply}");
    let msg = reply["error"]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("may or may not have been applied"), "{reply}");
}

#[test]
fn serving_actor_waits_on_a_client_that_is_slow_to_read() {
    let sb = Sandbox::new();
    assert_imported(&sb.import());
    let slow = std::os::unix::net::UnixStream::connect(sb.sock()).unwrap();
    let mut writer = slow.try_clone().unwrap();
    const N: usize = 20_000;
    std::thread::spawn(move || {
        let req = r#"{"jsonrpc":"2.0","id":1,"method":"version","params":{}}"#;
        for _ in 0..N {
            writeln!(writer, "{req}").unwrap();
        }
    });
    // Longer than an exiting actor gives a client that is not reading.
    std::thread::sleep(Duration::from_secs(11));
    slow.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut reader = BufReader::new(&slow);
    for i in 0..N {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let answer: serde_json::Value = serde_json::from_str(&line)
            .unwrap_or_else(|_| panic!("answer {i} of {N} cut: {line:?}"));
        assert_eq!(answer["id"], 1);
    }
}

#[test]
fn exiting_actor_gives_a_client_already_slow_the_full_write_limit() {
    let sb = Sandbox::new();
    assert_imported(&sb.import());
    let old = sb.actor_pid();
    let slow = std::os::unix::net::UnixStream::connect(sb.sock()).unwrap();
    let mut writer = slow.try_clone().unwrap();
    const N: usize = 20_000;
    std::thread::spawn(move || {
        let req = r#"{"jsonrpc":"2.0","id":1,"method":"version","params":{}}"#;
        for _ in 0..N {
            if writeln!(writer, "{req}").is_err() {
                break;
            }
        }
    });
    // Stalled longer than the write limit before the exit starts, then
    // back to reading well within the limit after it.
    std::thread::sleep(Duration::from_millis(10_500));
    sb.replace_exe();
    std::thread::sleep(Duration::from_millis(1_500));
    slow.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut reader = BufReader::new(&slow);
    let mut answered = 0;
    for _ in 0..N {
        let mut line = String::new();
        if let Err(e) = reader.read_line(&mut line) {
            panic!("connection cut after {answered} answers: {e}");
        }
        match serde_json::from_str::<serde_json::Value>(&line) {
            // A refusal, its handler's (with the request's id) or the exit's:
            // the actor started nothing more, and closes the connection.
            Ok(answer) if kodex::actor::not_started(&answer) => break,
            Ok(answer) if answer["id"] == 1 => answered += 1,
            _ => panic!("answer {answered} was cut: {line:?}"),
        }
    }
    assert!(answered > 0);
    drop(reader);
    drop(slow);
    assert!(
        gone_within(old, Duration::from_secs(15)),
        "actor {old} left"
    );
}

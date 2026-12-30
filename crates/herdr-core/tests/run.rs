//! `hc run` works like a bash tool: it waits until the program is not
//! working (it exits, or says it is idle, done, blocked or error) and hands
//! back the output, the exit code as its own. A timeout leaves it running.

#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::*;

fn hc(s: &Session, args: &[&str]) -> (i32, String) {
    let out = s.hc(args);
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned())
}

#[test]
fn initial_size_is_optional_and_applies_before_the_program_starts() {
    use serde_json::{Value, json};
    let s = Session::new();
    s.json(&["server", "start"]);
    let mut conn = s.connect();
    for (id, size, expected) in [(1, Value::Null, "120 200"), (2, json!({"cols": 73, "rows": 19}), "19 73")] {
        let mut params = json!({"argv": ["sh", "-c", "stty size"], "wait": true});
        if !size.is_null() {
            params["size"] = size;
        }
        let reply = conn.call(id, "terminal.run", params);
        assert_eq!(reply["result"]["output"].as_str().unwrap().trim(), expected, "{reply}");
    }
    for size in [json!({"cols": 0, "rows": 19}), json!({"cols": 73, "rows": 0}), json!({"cols": 73})] {
        let reply = conn.call(3, "terminal.run", json!({"argv": ["sh", "-c", "stty size"], "size": size}));
        assert_eq!(reply["error"]["data"]["kind"], "invalid_params", "{reply}");
    }
}

#[test]
fn initial_display_answers_the_programs_first_color_query() {
    use serde_json::json;
    let s = Session::new();
    s.json(&["server", "start"]);
    let mut conn = s.connect();
    // Asks for the background at once, like a TUI at startup, before any viewer attaches.
    let probe = "stty raw -echo min 0 time 10; printf '\\033]11;?\\033\\\\'; r=$(dd bs=256 count=1 2>/dev/null); \
                 stty sane; printf '%s' \"$r\" | od -An -c | tr -d ' \\n'";
    let params = json!({"argv": ["sh", "-c", probe], "wait": true, "display": {"bg": "#fbfcfb"}});
    let reply = conn.call(1, "terminal.run", params);
    assert!(reply["result"]["output"].as_str().unwrap().contains("fbfb/fcfc/fbfb"), "{reply}");
}

#[test]
fn xtversion_matches_the_programs_terminal_identity() {
    use serde_json::json;
    let s = Session::new();
    s.json(&["server", "start"]);
    let mut conn = s.connect();
    let probe = r#"
        stty raw -echo min 0 time 10
        printf '\033[>0q'
        reply=$(dd bs=256 count=1 2>/dev/null)
        stty sane
        expected=$(printf '\033P>|%s%s\033\\' "$TERM_PROGRAM" "${TERM_PROGRAM_VERSION:+ $TERM_PROGRAM_VERSION}")
        if [ "$reply" = "$expected" ]; then printf 'matched'; else printf 'unexpected XTVERSION reply'; fi
        printf ' version=%s\n' "$TERM_PROGRAM_VERSION"
    "#;
    for (id, env, version) in [
        (1, json!({}), ghostty_vt::VERSION),
        (2, json!({"TERM_PROGRAM": "client"}), ""),
        (3, json!({"TERM_PROGRAM_VERSION": "custom"}), "custom"),
    ] {
        let params = json!({"argv": ["sh", "-c", probe], "env": env, "wait": true});
        let reply = conn.call(id, "terminal.run", params);
        assert_eq!(reply["result"]["output"].as_str().unwrap().trim(), format!("matched version={version}"), "{reply}");
    }
}

#[test]
fn callers_use_the_cores_terminal_identity() {
    let mut s = Session::new();
    s.env.extend(
        [("TERM", "dumb"), ("COLORTERM", ""), ("TERM_PROGRAM", "agent"), ("TERM_PROGRAM_VERSION", "1")]
            .map(|(k, v)| (k.into(), v.into())),
    );
    let probe =
        r#"sh -c 'printf "identity=%s:%s:%s:%s\n" "$TERM" "$COLORTERM" "$TERM_PROGRAM" "${TERM_PROGRAM_VERSION-}"'"#;
    let expected = format!("identity=xterm-256color:truecolor:ghostty:{}", ghostty_vt::VERSION);
    let (code, out) = hc(&s, &["run", probe]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out.trim(), expected, "{out:?}");

    // The outer pane supplies a real PTY to the nested CLI.
    let command =
        format!("TERM=xterm-kitty COLORTERM=24bit TERM_PROGRAM=kitty TERM_PROGRAM_VERSION=0.40 {BIN} run {probe}");
    let (code, out) = hc(&s, &["run", "sh", "-c", &command]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out.trim(), expected, "{out:?}");

    let reply = s.connect().call(
        1,
        "terminal.run",
        serde_json::json!({
            "argv": ["sh", "-c", "printf '%s:%s:%s:%s' \"$TERM\" \"$COLORTERM\" \"$TERM_PROGRAM\" \"$TERM_PROGRAM_VERSION\""],
            "env": {"TERM": "vt100", "COLORTERM": "24bit", "TERM_PROGRAM": "client", "TERM_PROGRAM_VERSION": "2"},
            "wait": true
        }),
    );
    assert_eq!(reply["result"]["output"].as_str().unwrap().trim(), "vt100:24bit:client:2", "{reply}");
}

#[test]
fn a_quick_command_returns_its_output_and_exit_code_and_leaves_no_note() {
    let mut s = Session::new();
    s.env.push(("HC_QUIET_MS".into(), "0".into()));
    let parent = run(&s, &["sh", "-c", &script(&s, "r state=idle; cat")]);
    let out = s.cmd().env("HC_TERMINAL_ID", &parent).args(["run", "sh", "-c", "echo hi; exit 3"]).output().unwrap();
    assert_eq!(out.status.code(), Some(3), "the program's exit code");
    assert!(String::from_utf8_lossy(&out.stdout).contains("hi"));
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(!text(&s, &parent).contains("<hc>"), "it saw the exit itself: no note\n{}", text(&s, &parent));

    let (code, out) = hc(&s, &["run", "echo a && echo b | tr b c"]);
    assert_eq!(code, 0);
    assert!(out.contains("a\nc"), "one quoted string is a shell line: {out:?}");
}

#[test]
fn a_waited_run_with_rm_returns_output_and_exit_before_removing_the_terminal() {
    let s = Session::new();
    let (code, out) = hc(&s, &["run", "--rm", "sh", "-c", "echo finished; exit 7"]);
    assert_eq!(code, 7, "{out:?}");
    assert_eq!(out.trim(), "finished\n[hc] t1 exited (exit 7)");
    assert!(!s.hc(&["get", "t1"]).status.success());
}

#[test]
fn restart_removes_a_saved_finished_rm_terminal() {
    let s = Session::new();
    s.json(&["run", "echo finished"]);
    s.json(&["server", "stop"]);

    // A core that exited before returning a waited run's result can leave this record behind.
    let state = s.root.join("state/herdr-core/test");
    let path = state.join("terminals.json");
    let snapshot = state.join("screens/t1.snap");
    let mut registry: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(snapshot.is_file());
    registry["terminals"]["1"]["rm"] = true.into();
    std::fs::write(&path, serde_json::to_vec(&registry).unwrap()).unwrap();

    s.json(&["server", "restart"]);
    assert_eq!(s.err(&["get", "t1"]).1["error"]["kind"], "not_found");
    assert!(!snapshot.exists());
}

#[test]
fn pagers_never_hold_a_run_and_huge_output_keeps_its_tail() {
    let s = Session::new();
    let repo = s.root.join("repo");
    std::fs::create_dir(&repo).unwrap();
    let r = repo.display().to_string();
    let setup = format!(
        "cd {r} && git init -q && for i in $(seq 1 150); do git -c user.name=t -c user.email=t@t commit -q --allow-empty -m c$i; done"
    );
    assert!(std::process::Command::new("sh").args(["-c", &setup]).status().unwrap().success());
    // Longer than the 120-row screen: git would open less and wait.
    let (code, out) = hc(&s, &["run", "--timeout", "10", "--cwd", &r, "git", "log", "--oneline"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains(" c1\n") || out.trim_end().ends_with(" c1"), "all of it, no pager");

    let (code, out) = hc(&s, &["run", "awk 'BEGIN{for(i=1;i<=1000;i++) printf \"%0180d\\n\", i}'"]);
    assert_eq!(code, 0);
    assert!(out.len() < 60_000, "capped: {} bytes", out.len());
    assert!(out.starts_with("[hc] earlier output cut: hc read t"), "{}", &out[..100]);
    assert!(out.trim_end().ends_with(&format!("{:0180}", 1000)), "the tail is kept");
}

#[test]
fn a_program_that_says_it_stopped_working_returns_and_a_slow_one_keeps_running() {
    let s = Session::new();
    let (code, out) = hc(
        &s,
        &["run", "sh", "-c", &script(&s, "r state=working; echo busy; sleep 0.4; echo ready; r state=idle; cat")],
    );
    assert_eq!(code, 0);
    assert!(out.contains("ready") && out.contains("idle"), "back once idle, not at working: {out:?}");

    let (code, out) = hc(&s, &["run", "--timeout", "0.5", "sh", "-c", "echo started; sleep 100"]);
    assert_eq!(code, 124, "timed out, like timeout(1)");
    assert!(out.contains("started") && out.contains("still running as t2"), "{out:?}");
    assert_eq!(get(&s, "t2")["state"], "live");

    let started = s.json(&["run", "--bg", "sleep", "100"]);
    assert_eq!((started["address"].as_str(), started["state"].as_str()), (Some("t3"), Some("live")), "--bg: at once");
    let full = s.json(&["run", "sh", "-c", "echo json"]);
    assert_eq!(
        (full["wait"]["exit_code"].as_i64(), full["output"].as_str().map(str::trim)),
        (Some(0), Some("json")),
        "{full}"
    );
}

fn start_core(s: &Session) {
    s.json(&["server", "status"]);
}

/// The folder a shell asked for and lost, and the parameters to run there.
fn gone(s: &Session) -> (String, serde_json::Value) {
    let gone = s.root.join("gone").display().to_string();
    let params = serde_json::json!({ "cwd": &gone });
    (gone, params)
}

#[test]
fn missing_folder_opens_a_plain_shell_in_home_and_says_so() {
    let s = Session::new();
    start_core(&s);
    let home = s.root.display().to_string();
    let (gone, params) = gone(&s);
    let reply = s.connect().call(1, "terminal.run", params);
    let t = reply["result"]["address"].as_str().unwrap_or_else(|| panic!("{reply}")).to_string();
    assert_eq!(reply["result"]["state"], "live", "{reply}");
    assert_eq!(reply["result"]["cwd"], home.as_str(), "{reply}");
    assert_eq!(get(&s, &t)["cwd"], home.as_str());
    let notice = format!("[hc] Working folder {gone:?} does not exist. Opened in home {home:?};");
    wait_until("the notice", || text(&s, &t).contains(&notice));
    assert_eq!(text(&s, &t).matches("[hc] Working folder").count(), 1);

    s.json(&["send", &t, r#"printf 'actual-directory:%s; logical-directory:%s\n' "$(pwd -P)" "$PWD""#]);
    let real = std::fs::canonicalize(&s.root).unwrap().display().to_string();
    wait_until("the shell's folder", || {
        let out = text(&s, &t);
        [&home, &real].iter().any(|pwd| out.contains(&format!("actual-directory:{real}; logical-directory:{pwd}")))
    });

    s.json(&["server", "restart"]);
    assert_eq!(get(&s, &t)["cwd"], home.as_str());
    let after = text(&s, &t);
    assert_eq!(after.matches("[hc] Working folder").count(), 1, "{after}");
}

#[test]
fn missing_folder_handling_leaves_other_shell_starts_alone() {
    use serde_json::json;
    let s = Session::new();
    // The core's folder is where a shell goes when none is asked for.
    let core_folder = s.root.join("core-folder");
    std::fs::create_dir(&core_folder).unwrap();
    assert!(s.cmd().current_dir(&core_folder).args(["server", "status"]).output().unwrap().status.success());
    let there = s.root.join("there");
    std::fs::create_dir(&there).unwrap();
    let there = there.display().to_string();
    let mut conn = s.connect();
    let usual = conn.call(1, "terminal.run", json!({"argv": ["true"]}))["result"]["cwd"].clone();
    for (params, cwd) in [(json!({"cwd": &there}), json!(there)), (json!({}), usual)] {
        let reply = conn.call(2, "terminal.run", params);
        assert_eq!(reply["result"]["cwd"], cwd, "{reply}");
        let t = reply["result"]["address"].as_str().unwrap().to_string();
        s.json(&["send", &t, "echo shell-$((6 * 7))"]);
        wait_until("the shell", || text(&s, &t).contains("shell-42"));
        assert!(!text(&s, &t).contains("[hc]"), "{}", text(&s, &t));
    }
}

#[test]
fn missing_folder_never_runs_a_command_elsewhere() {
    use serde_json::json;
    let s = Session::new();
    start_core(&s);
    let templates = s.root.join("config/herdr-core/templates");
    std::fs::create_dir_all(&templates).unwrap();
    let marker = |name: &str| s.root.join(name).display().to_string();
    std::fs::write(templates.join("probe.md"), format!("---\ncommand: touch {}\n---\n", marker("template-ran")))
        .unwrap();
    let (gone, _) = gone(&s);
    let mut conn = s.connect();
    for params in [
        json!({"argv": ["sh", "-c", format!("touch {}", marker("argv-ran"))], "cwd": &gone}),
        json!({"argv": ["/bin/sh"], "cwd": &gone}),
        json!({"line": format!("touch {}", marker("line-ran")), "cwd": &gone}),
        json!({"argv": ["probe"], "cwd": &gone}),
    ] {
        let reply = conn.call(1, "terminal.run", params);
        assert_eq!(reply["error"]["data"]["kind"], "spawn_failed", "{reply}");
        let message = reply["error"]["message"].as_str().unwrap();
        assert!(message.contains("working folder does not exist"), "{reply}");
        assert_eq!(message.matches(&format!("in folder {gone:?}")).count(), 1, "{reply}");
    }
    assert_eq!(s.json(&["ls", "--all"])["terminals"], json!([]));
    for name in ["argv-ran", "line-ran", "template-ran"] {
        assert!(!s.root.join(name).exists(), "{name}");
    }
}

#[test]
fn missing_folder_is_told_apart_from_other_spawn_failures() {
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    let s = Session::new();
    start_core(&s);
    let (gone, params) = gone(&s);
    let mut conn = s.connect();
    let mut failure = |params: serde_json::Value| {
        let reply = conn.call(1, "terminal.run", params);
        assert_eq!(reply["error"]["data"]["kind"], "spawn_failed", "{reply}");
        reply["error"]["message"].as_str().unwrap().to_string()
    };

    let program = failure(json!({"argv": ["/no/such/program"], "cwd": &s.root}));
    assert!(program.contains("cannot start \"/no/such/program\""), "{program}");
    assert!(!program.contains("working folder"), "{program}");

    let file = s.root.join("a-file");
    std::fs::write(&file, "").unwrap();
    let not_a_folder = failure(json!({"cwd": &file}));
    assert!(not_a_folder.contains("cannot start") && !not_a_folder.contains("working folder"), "{not_a_folder}");

    // Root enters any folder.
    if unsafe { libc::geteuid() } != 0 {
        let locked = s.root.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600)).unwrap();
        let denied = failure(json!({"cwd": &locked}));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(denied.contains("Permission denied") && !denied.contains("working folder"), "{denied}");
    }

    std::fs::create_dir_all(s.root.join("config/herdr-core")).unwrap();
    std::fs::write(s.root.join("config/herdr-core/config.toml"), "shell = [\"/no/such/shell\"]\n").unwrap();
    let here = failure(json!({"cwd": &s.root}));
    assert!(here.contains("cannot start \"/no/such/shell\"") && !here.contains("working folder"), "{here}");
    let both = failure(params);
    let home = s.root.display().to_string();
    assert!(both.contains(&format!("cannot start \"/no/such/shell\" in home {home:?}")), "{both}");
    assert!(both.contains(&format!("in folder {gone:?}")), "{both}");

    assert_eq!(s.json(&["ls", "--all"])["terminals"], json!([]));
}

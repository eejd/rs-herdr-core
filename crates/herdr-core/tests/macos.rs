#![cfg(target_os = "macos")]

mod common;

use common::*;
use serde_json::Value;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

fn coalition(pid: i64) -> u64 {
    let mut info = [0u64; 5];
    let size = std::mem::size_of_val(&info) as i32;
    let read = unsafe { libc::proc_pidinfo(pid as i32, 20, 0, info.as_mut_ptr().cast(), size) };
    assert_eq!(read, size, "coalition lookup for {pid}");
    info[0]
}

fn responsible(pid: i64) -> i64 {
    let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"responsibility_get_pid_responsible_for_pid".as_ptr()) };
    assert!(!symbol.is_null(), "responsibility lookup unavailable");
    let lookup: unsafe extern "C" fn(libc::pid_t) -> libc::pid_t = unsafe { std::mem::transmute(symbol) };
    unsafe { lookup(pid as libc::pid_t) as i64 }
}

fn gui() -> bool {
    let domain = format!("gui/{}", unsafe { libc::getuid() });
    let available = Command::new("/bin/launchctl").args(["print", &domain]).output().unwrap().status.success();
    if !available {
        eprintln!("skipping: no GUI launchd domain");
    }
    available
}

fn independent(s: &Session, pid: i64) -> bool {
    if coalition(pid) != coalition(std::process::id() as i64) {
        return true;
    }
    let log = std::fs::read_to_string(s.root.join("state/herdr-core/test/core.log")).unwrap_or_default();
    if log.contains("launchctl bootstrap")
        && ["Operation not permitted", "Not privileged", "Permission denied"].iter().any(|error| log.contains(error))
    {
        eprintln!("skipping: bootstrap denied by this environment: {log}");
        return false;
    }
    panic!("core did not leave caller's coalition: {log}");
}

#[test]
fn executable_has_bound_core_identity_and_usage_descriptions() {
    let output = Command::new("/usr/bin/otool").args(["-P", BIN]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let plist = String::from_utf8(output.stdout).unwrap();
    for value in ["dev.herdr.core", "Herdr Core", "NSLocalNetworkUsageDescription", "NSAppleEventsUsageDescription"] {
        assert!(plist.contains(value), "{plist}");
    }
    assert!(!plist.contains("@VERSION@"), "{plist}");
}

#[test]
fn launchd_core_and_program_survive_the_launcher_and_leave_no_job() {
    if !gui() {
        return;
    }
    let s = Session::new();
    let child = s.cmd().args(["server", "status"]).stdout(Stdio::piped()).spawn().unwrap();
    let launcher = child.id();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let first: Value = serde_json::from_slice(&output.stdout).unwrap();
    let core = first["pid"].as_i64().unwrap();
    if !independent(&s, core) {
        return;
    }
    let meta = std::fs::metadata(s.root.join("state/herdr-core/test/core.log")).unwrap();
    assert_eq!(meta.uid(), unsafe { libc::getuid() }, "first log belongs to the caller");
    let jobs = Command::new("/bin/launchctl").arg("list").output().unwrap();
    assert!(
        !String::from_utf8_lossy(&jobs.stdout).contains(&format!("dev.herdr.core.{launcher}.")),
        "one-shot job removed"
    );

    let id = run(
        &s,
        &["sh", "-c", "printf '%s %s %s\\n' $$ \"${HC_LAUNCHD_DETACH-unset}\" \"$XPC_SERVICE_NAME\"; exec sleep 300"],
    );
    let mut line = String::new();
    wait_until("program output", || {
        line = String::from_utf8(s.hc(&["read", &id]).stdout).unwrap();
        line.contains("unset 0")
    });
    let program: i64 = line.split_whitespace().next().unwrap().parse().unwrap();
    assert_eq!(coalition(program), coalition(core));
    let holder = s.json(&["server", "status"])["holder"]["pid"].as_i64().unwrap();
    assert_eq!(responsible(core), core, "detached core is live and responsible");
    assert_eq!(responsible(holder), holder, "holder owns its responsibility");
    assert_eq!(responsible(program), holder, "terminal programs must not disclaim");
    s.json(&["server", "restart"]);
    wait_until("new core", || s.json(&["server", "status"])["pid"].as_i64() != Some(core));
    assert!(pid_alive(program), "holder kept the terminal across handover");
    assert_eq!(responsible(program), holder, "responsibility survives the old core exiting");
    s.json(&["server", "stop"]);
    wait_until("program stopped", || !pid_alive(program));
    assert!(!s.socket().exists());
}

#[test]
fn launchd_core_registers_the_host_shutdown_watch() {
    if !gui() {
        return;
    }
    let s = Session::new();
    let core = s.json(&["server", "status"])["pid"].as_i64().unwrap();
    if !independent(&s, core) {
        return;
    }
    let log = std::fs::read_to_string(s.root.join("state/herdr-core/test/core.log")).unwrap();
    assert!(!log.contains("cannot watch host shutdown"), "{log}");
}

#[test]
fn a_direct_serve_from_an_old_launcher_relaunches_before_taking_the_lock() {
    if !gui() {
        return;
    }
    let s = Session::new();
    // An old binary may have passed an earlier fallback marker on. It is
    // scoped to its original launcher, not permission to skip future escapes.
    let mut launcher = s.cmd().env("HC_LAUNCHD_DIRECT", "0").arg("serve").spawn().unwrap();
    wait_until("core listening", || s.connect_ok());
    let pid = s.json(&["server", "status"])["pid"].as_i64().unwrap();
    if !independent(&s, pid) {
        s.json(&["server", "stop"]);
        launcher.wait().unwrap();
        return;
    }
    assert!(launcher.wait().unwrap().success());
    assert_ne!(pid, launcher.id() as i64);
}

#[test]
fn launchd_preserves_environment_bytes_and_hard_file_limit_without_its_own_variables() {
    if !gui() {
        return;
    }
    let s = Session::new();
    let mut cmd = s.cmd();
    cmd.args(["server", "start"])
        .env("LESS_TERMCAP_md", "\x1b[1m\r")
        .env("HC_TEST_NONUTF8", OsString::from_vec(vec![0xff]));
    let limit = libc::rlimit { rlim_cur: 512, rlim_max: 1024 };
    unsafe {
        cmd.pre_exec(move || {
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let status: Value = serde_json::from_slice(&out.stdout).unwrap();
    if !independent(&s, status["pid"].as_i64().unwrap()) {
        return;
    }
    let out = s.hc(&["exec", "sh", "-c", "ulimit -Sn; ulimit -Hn; printf '%s' \"$LESS_TERMCAP_md\"; printf '\\n%s %s %s' \"${HC_LAUNCHD_DETACH-unset}\" \"${HC_LAUNCHD_DIRECT-unset}\" \"$XPC_SERVICE_NAME\""]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"1024\n1024\n\x1b[1m\r\nunset unset 0");
}

#[test]
fn resource_limits_survive_launchd_except_the_raised_nofile_soft_limit() {
    if !gui() {
        return;
    }
    let s = Session::new();
    let resources = [
        libc::RLIMIT_CPU,
        libc::RLIMIT_FSIZE,
        libc::RLIMIT_DATA,
        libc::RLIMIT_STACK,
        libc::RLIMIT_CORE,
        libc::RLIMIT_AS,
        libc::RLIMIT_MEMLOCK,
        libc::RLIMIT_NPROC,
        libc::RLIMIT_NOFILE,
    ];
    let limits: Vec<_> = resources
        .into_iter()
        .map(|resource| {
            let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            assert_eq!(unsafe { libc::getrlimit(resource, &mut limit) }, 0);
            let (soft, hard) = match resource {
                libc::RLIMIT_CORE => (123456, 123456),
                libc::RLIMIT_CPU => (1234, 2345),
                libc::RLIMIT_STACK => (16 * 1024 * 1024, 32 * 1024 * 1024),
                _ => (limit.rlim_cur, limit.rlim_max),
            };
            (resource, soft, hard)
        })
        .collect();
    let starter_limits = limits.clone();
    let mut cmd = s.cmd();
    cmd.args(["server", "status"]);
    unsafe {
        cmd.pre_exec(move || {
            for &(resource, soft, hard) in &starter_limits {
                if ![libc::RLIMIT_CORE, libc::RLIMIT_CPU, libc::RLIMIT_STACK].contains(&resource) {
                    continue;
                }
                let limit = libc::rlimit { rlim_cur: soft, rlim_max: hard };
                if libc::setrlimit(resource, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let status: Value = serde_json::from_slice(&out.stdout).unwrap();
    if !independent(&s, status["pid"].as_i64().unwrap()) {
        return;
    }
    let out = s.hc(&[
        "exec",
        "python3",
        "-c",
        &format!("import resource,json; print(json.dumps([resource.getrlimit(i) for i in range({})]))", limits.len()),
    ]);
    assert!(out.status.success(), "{out:?}");
    let actual: Vec<(i64, i64)> = serde_json::from_slice(&out.stdout).unwrap();
    let expected: Vec<_> = limits
        .iter()
        .map(|&(resource, soft, hard)| {
            let soft = if resource == libc::RLIMIT_NOFILE { soft.max(hard.min(8192)) } else { soft };
            (soft as i64, hard as i64)
        })
        .collect();
    for (name, resource) in [("CORE", libc::RLIMIT_CORE), ("CPU", libc::RLIMIT_CPU), ("STACK", libc::RLIMIT_STACK)] {
        eprintln!("{name}: starter {:?}, program {:?}", expected[resource as usize], actual[resource as usize]);
    }
    assert_eq!(actual, expected, "Darwin limits are inherited, except the raised NOFILE soft limit");
}

#[test]
fn serve_help_does_not_start_a_core_and_leading_global_options_still_escape() {
    let s = Session::new();
    let out = s.hc(&["serve", "--help"]);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("Usage:"), "{out:?}");
    assert!(!s.socket().exists(), "help must not start a core");
    let out = s.hc(&["serve", "--not-a-real-flag"]);
    assert!(!out.status.success());
    assert!(!s.socket().exists(), "invalid arguments must not start a core");
    if !gui() {
        return;
    }
    let mut launcher = s.cmd().args(["--json", "serve"]).spawn().unwrap();
    wait_until("core listening", || s.connect_ok());
    let pid = s.json(&["server", "status"])["pid"].as_i64().unwrap();
    if !independent(&s, pid) {
        s.json(&["server", "stop"]);
        launcher.wait().unwrap();
        return;
    }
    assert!(launcher.wait().unwrap().success());
}

#[test]
fn ssh_starts_directly_without_an_app_lifetime_warning() {
    let mut s = Session::new();
    s.env.push(("SSH_CONNECTION".into(), "test".into()));
    let pid = s.json(&["server", "status"])["pid"].as_i64().unwrap();
    assert_eq!(coalition(pid), coalition(std::process::id() as i64));
    let log = std::fs::read_to_string(s.root.join("state/herdr-core/test/core.log")).unwrap();
    assert!(!log.contains("launchd startup failed"), "{log}");
}

#[test]
fn launchd_failure_logs_once_and_preserves_direct_start() {
    let s = Session::new();
    let cwd = s.root.join("line\rbreak");
    std::fs::create_dir(&cwd).unwrap();
    let out = s.cmd().env("HC_LAUNCHD_DOMAIN", "gui").current_dir(cwd).args(["server", "status"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let status: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(coalition(status["pid"].as_i64().unwrap()), coalition(std::process::id() as i64));
    let log = std::fs::read_to_string(s.root.join("state/herdr-core/test/core.log")).unwrap();
    assert_eq!(log.matches("launchd startup failed; starting directly").count(), 1, "{log}");
    assert!(log.contains("XML control character"), "{log}");
}

fn configure_domain(s: &Session, domain: &str) {
    let dir = s.root.join("config/herdr-core");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), format!("launchd_domain = \"{domain}\"\n")).unwrap();
}

/// Selects the user domain by config alone, or by the environment over a gui config.
fn user_session(by_config: bool) -> Session {
    let mut s = Session::new();
    configure_domain(&s, if by_config { "user" } else { "gui" });
    if !by_config {
        s.env.push(("HC_LAUNCHD_DOMAIN".into(), "user".into()));
    }
    s
}

fn refused(cmd: &mut Command) -> String {
    let error = String::from_utf8(failed(cmd, Stdio::piped()).stderr).unwrap();
    assert!(error.contains("refusing direct start"), "{cmd:?}: {error}");
    error
}

/// Output of a command that must fail by itself; a core serving in-process would never end.
fn failed(cmd: &mut Command, stderr: Stdio) -> std::process::Output {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(stderr).spawn().unwrap();
    let start = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > std::time::Duration::from_secs(10) {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("still running instead of refusing: {cmd:?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success(), "{cmd:?}: {out:?}");
    out
}

#[test]
fn a_failed_user_domain_launch_never_starts_directly() {
    for by_config in [true, false] {
        let s = user_session(by_config);
        let cwd = s.root.join("line\rbreak");
        std::fs::create_dir(&cwd).unwrap();
        let log = s.root.join("state/herdr-core/test/core.log");
        let starts = [["server", "status"], ["server", "start"], ["--json", "serve"]];
        for (tries, args) in starts.iter().enumerate() {
            let mut cmd = s.cmd();
            // What an older launcher passes when its own launch failed.
            cmd.env("HC_LAUNCHD_DIRECT", std::process::id().to_string());
            let error = refused(cmd.current_dir(&cwd).args(args));
            assert!(error.contains("XML control character"), "{args:?}: {error}");
            let log = std::fs::read_to_string(&log).unwrap();
            assert_eq!(log.matches("refusing direct start").count(), tries + 1, "{args:?}: {log}");
            assert!(!log.contains("starting directly"), "{args:?}: {log}");
            assert!(!s.socket().exists(), "{args:?} left a core");
        }
        // The command still says why when it cannot log.
        std::fs::remove_file(&log).unwrap();
        std::fs::create_dir(&log).unwrap();
        for args in [["server", "status"], ["--json", "serve"]] {
            refused(s.cmd().args(args));
            assert!(!s.socket().exists(), "{args:?} left a core");
        }
        std::fs::remove_dir(&log).unwrap();
        // An older launcher starts a detached core with the log as its stderr.
        let stderr = std::fs::File::create(&log).unwrap();
        let mut cmd = s.cmd();
        cmd.arg("serve").env("HC_LAUNCHD_DIRECT", std::process::id().to_string()).current_dir(&cwd);
        failed(&mut cmd, stderr.into());
        let log = std::fs::read_to_string(&log).unwrap();
        assert_eq!(log.matches("refusing direct start").count(), 1, "{log}");
    }
}

#[test]
fn a_home_honors_its_commands_launchd_domain_when_the_launch_fails() {
    if std::env::var_os("SSH_CONNECTION").is_some() {
        eprintln!("skipping: SSH starts bypass launchd");
        return;
    }
    let s = Session::new();
    let cwd = s.root.join("line\rbreak");
    std::fs::create_dir(&cwd).unwrap();
    let log = s.root.join("home.log");
    let mut cmd = s.cmd();
    cmd.args(["home", "serve"]).current_dir(cwd).env("HC_LAUNCHD_DOMAIN", "user");
    let error = herdr_core::platform::spawn_core_job(&mut cmd, &log, true).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("refusing direct start"), "{error}");
    assert!(!cmd.get_envs().any(|(key, _)| key == "HC_LAUNCHD_DIRECT"));
    cmd.env("HC_LAUNCHD_DOMAIN", "gui");
    assert!(!herdr_core::platform::spawn_core_job(&mut cmd, &log, true).unwrap(), "a gui launch may fall back");
    let log = std::fs::read_to_string(log).unwrap();
    assert_eq!(log.matches("refusing direct start").count(), 1, "{log}");
    assert_eq!(log.matches("starting directly").count(), 1, "{log}");
}

const AGENT: &str = "printf 'agent=%s.' \"${SSH_AUTH_SOCK-unset}\"";

fn live_agent(s: &mut Session) -> (std::os::unix::net::UnixListener, String) {
    let path = s.root.join("agent.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let path = path.to_str().unwrap().to_owned();
    s.env.push(("SSH_AUTH_SOCK".into(), path.clone()));
    (listener, path)
}

/// Whether this core runs in the user domain rather than in the test's own session.
fn background(s: &Session) -> bool {
    let out = s.hc(&["exec", "/bin/launchctl", "managername"]);
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).trim() == "Background"
}

fn assert_no_agent(s: &Session) -> String {
    assert_eq!(String::from_utf8_lossy(&s.hc(&["exec", AGENT]).stdout), "agent=unset.");
    let terminal = run(s, &["sh", "-c", &format!("{AGENT}; exec sleep 300")]);
    wait_until("terminal output", || text(s, &terminal).contains("agent="));
    assert!(text(s, &terminal).contains("agent=unset."), "{}", text(s, &terminal));
    terminal
}

fn user_domain() -> bool {
    let domain = format!("user/{}", unsafe { libc::getuid() });
    let available = Command::new("/bin/launchctl").args(["print", &domain]).output().unwrap().status.success();
    if !available {
        eprintln!("skipping: no user launchd domain");
    }
    available
}

#[test]
fn a_background_core_passes_on_only_an_explicit_ssh_agent() {
    if !user_domain() {
        return;
    }
    for (by_config, start) in [(true, "status"), (false, "start")] {
        let mut s = user_session(by_config);
        let (_listener, _) = live_agent(&mut s);
        s.json(&["server", start]);
        assert!(background(&s), "the core must run in the user domain");
        let kept = assert_no_agent(&s);
        let pid = get(&s, &kept)["pid"].clone();
        for restart in [&["server", "restart"][..], &["server", "restart", "--fresh"]] {
            let core = s.json(&["server", "status"])["pid"].clone();
            s.json(restart);
            wait_until("new core", || s.json(&["server", "status"])["pid"] != core);
            assert!(background(&s), "{restart:?}");
            assert_no_agent(&s);
            assert_eq!(get(&s, &kept)["pid"], pid, "{restart:?} kept the terminal");
        }
        let params = serde_json::json!({
            "env": {"SSH_AUTH_SOCK": "/explicit"}, "argv": ["sh", "-c", AGENT], "wait": true,
        });
        let reply = s.connect().call(1, "terminal.run", params);
        assert_eq!(reply["result"]["output"].as_str().unwrap().trim(), "agent=/explicit.", "{reply}");
        assert_no_agent(&s);
    }
}

#[test]
fn a_holder_starting_a_background_core_drops_the_saved_ssh_agent() {
    if !user_domain() {
        return;
    }
    let mut s = user_session(true);
    let (_listener, _) = live_agent(&mut s);
    s.env.push(("HC_HOLDER_GRACE_MS".into(), "100".into()));
    let terminal = run(&s, &["sleep", "100"]);
    let pid = get(&s, &terminal)["pid"].clone();
    let core = s.json(&["server", "status"])["pid"].clone();
    let mut environment: std::collections::BTreeMap<_, _> = s
        .cmd()
        .get_envs()
        .filter_map(|(key, value)| Some((key.to_str()?.to_owned(), value?.to_str()?.to_owned())))
        .collect();
    environment.insert("HC_CALLER_ONLY".into(), "fresh".into());
    let reply = s.connect().call(1, "server.restart", serde_json::json!({"environment": environment}));
    assert!(reply.get("error").is_none(), "{reply}");
    // Connect only: the holder must launch the successor, never this test.
    wait_until("holder starts the replacement core", || {
        let Ok(stream) = herdr_core::platform::connect(&s.socket()) else { return false };
        herdr_core::client::call(&stream, "server.status", serde_json::json!({}))
            .is_ok_and(|status| status["pid"] != core)
    });
    assert!(background(&s));
    assert_eq!(s.hc(&["exec", "printf '%s' \"$HC_CALLER_ONLY\""]).stdout, b"fresh", "the saved environment applied");
    assert_no_agent(&s);
    assert_eq!(get(&s, &terminal)["pid"], pid);
}

#[test]
fn gui_and_ssh_cores_keep_the_callers_ssh_agent() {
    for ssh in [true, false] {
        if !ssh && !gui() {
            continue;
        }
        let mut s = Session::new();
        // SSH bypasses launchd whatever the domain.
        configure_domain(&s, if ssh { "user" } else { "gui" });
        if ssh {
            s.env.push(("SSH_CONNECTION".into(), "test".into()));
        }
        let (_listener, path) = live_agent(&mut s);
        let pid = s.json(&["server", "start"])["pid"].as_i64().unwrap();
        if !ssh && !independent(&s, pid) {
            continue;
        }
        assert_eq!(String::from_utf8_lossy(&s.hc(&["exec", AGENT]).stdout), format!("agent={path}."), "ssh {ssh}");
    }
}

#[test]
fn an_old_core_hands_over_to_an_independent_fixed_core() {
    if !gui() {
        return;
    }
    let Some(old) = std::env::var_os("HC_OLD_BIN") else {
        eprintln!("skipping: no HC_OLD_BIN");
        return;
    };
    let mut s = Session::new();
    let bin = s.root.join(".local/bin/herdr-core");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::copy(&old, &bin).unwrap();
    s.bin = bin;
    let id = run(&s, &["sh", "-c", "echo before; while read line; do echo got-$line; done"]);
    wait_until("old terminal output", || text(&s, &id).contains("before"));
    let old_pid = s.json(&["server", "status"])["pid"].as_i64().unwrap();
    // The updater AND the serving core here are still the installed baseline.
    // The old CLI remembers this install path, replaces itself, then starts
    // the new `serve` directly, exactly as Herdr.app's hc update does.
    let out = s.hc(&["update", "--from", BIN]);
    assert!(out.status.success(), "{out:?}");
    wait_until("replacement core", || s.connect_ok() && s.json(&["server", "status"])["pid"].as_i64() != Some(old_pid));
    let pid = s.json(&["server", "status"])["pid"].as_i64().unwrap();
    if !independent(&s, pid) {
        return;
    }
    s.json(&["send", &id, "after"]);
    wait_until("terminal survived old handover", || text(&s, &id).contains("got-after"));
    let fresh = run(&s, &["sh", "-c", "echo $$; exec sleep 300"]);
    let mut program = None;
    wait_until("new program after old updater", || {
        program = text(&s, &fresh).trim().parse::<i64>().ok();
        program.is_some()
    });
    assert_eq!(coalition(program.unwrap()), coalition(pid), "new holder and terminals belong to the fixed core");
    assert_eq!(get(&s, &id)["state"], "live");
}

//! The `kkt` command: on its own it explains itself, and `kkt serve` starts
//! and serves the web page.

#[path = "common/home.rs"]
mod home;
use kkt_scratch as scratch;
#[path = "common/serving.rs"]
mod serving;
use home::OwnHome;

use std::process::Stdio;
use tokio::process::Command;

const KKT: &str = env!("CARGO_BIN_EXE_kkt");

#[tokio::test]
async fn version_names_the_app_and_matches_the_package_version() {
    let home = scratch::Dir::new("kkt-version");
    let out = Command::new(KKT)
        .arg("--version")
        .own_home(&home)
        .output()
        .await
        .expect("run kkt");
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).expect("version text"),
        format!("kashkeshet {}\n", env!("CARGO_PKG_VERSION"))
    );
}

#[cfg(unix)]
#[test]
fn a_closed_standard_output_ends_a_command_quietly() {
    // As with `kkt status | head`: the reader has gone before kkt writes.
    use std::os::unix::process::ExitStatusExt;
    let home = scratch::Dir::new("kkt-closed-out");
    for args in [&["status"][..], &["--version"]] {
        let (reader, writer) = std::io::pipe().expect("pipe");
        drop(reader);
        let out = std::process::Command::new(KKT)
            .args(args)
            .own_home(&home)
            .stdin(Stdio::null())
            .stdout(writer)
            .stderr(Stdio::piped())
            .output()
            .expect("run kkt");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
        // Ended by SIGPIPE, as other Unix commands are, or exited cleanly.
        assert!(
            out.status.signal() == Some(13) || out.status.success(),
            "{args:?}: {:?} {stderr}",
            out.status
        );
    }
    // A closed error output, as with `kkt key show 2>&-` piped away: the
    // error ends the command as SIGPIPE does, with no panic (#705).
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    let out = std::process::Command::new(KKT)
        .args(["key", "show", "--key-file", "/no/such/key"])
        .own_home(&home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(writer)
        .output()
        .expect("run kkt");
    assert_eq!(out.status.signal(), Some(13), "{:?}", out.status);
}

/// A command's own log lines go to its output too: when that output is
/// closed, the first log line ends the command, before it changes anything,
/// as it did before kkt-terminal took over the closed output (#705). In a
/// fresh home, `kkt connect --write` logs that it made a default access key
/// before it writes the client's config.
#[cfg(unix)]
#[test]
fn a_commands_first_log_line_to_a_closed_output_ends_it_before_it_changes_anything() {
    use std::os::unix::process::ExitStatusExt;
    let home = scratch::Dir::new("kkt-closed-log");
    std::fs::create_dir_all(home.join("codex")).expect("codex folder");
    let config = home.join("codex/config.toml");
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    let out = std::process::Command::new(KKT)
        .args(["connect", "codex", "--write", "--client-config"])
        .arg(&config)
        .own_home(&home)
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .expect("run kkt");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.signal(), Some(13), "{:?} {stderr}", out.status);
    assert!(!config.exists(), "the client's config was written");
}

#[tokio::test]
async fn kkt_alone_prints_help() {
    let home = scratch::Dir::new("kkt-alone");
    let out = Command::new(KKT)
        .own_home(&home)
        .output()
        .await
        .expect("run kkt");
    assert!(!out.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("Usage: kkt <COMMAND>"), "{text}");
    assert!(text.contains("kkt serve"), "{text}");
}

/// Asked for port 0, `kkt serve` listens on a port the system chooses and
/// says which in a line of its own, after the "listening" line it has
/// always printed.
#[tokio::test]
async fn kkt_serve_starts_and_serves() {
    let dir = scratch::Dir::new("kashkeshet-kkt");
    let mut command = Command::new(KKT);
    command
        .arg("serve")
        .arg("--db")
        .arg(dir.join("kkt.db"))
        .arg("--no-access-key")
        .own_home(&dir);
    let mut server = serving::start(command).await;

    let lines: Vec<&str> = server.log.lines().collect();
    let [.., listening, bound] = lines[..] else {
        panic!("too few lines: {}", server.log);
    };
    assert!(
        listening.contains("listening: web page http://127.0.0.1:0/ ,"),
        "{listening}"
    );
    assert!(
        bound.ends_with(&format!("bound to {}", server.bind())),
        "{bound}"
    );
    assert_ne!(server.addr.port(), 0);

    let page = reqwest::get(format!("{}/", server.base()))
        .await
        .expect("get /");
    assert!(page.status().is_success());
    assert!(
        page.text()
            .await
            .expect("body")
            .contains("Kashkeshet (kkt)")
    );
    assert!(dir.join("kkt.db").exists());

    server.child.kill().await.expect("stop kkt");
}

/// A server that must be given its port, and finds another kkt server
/// already on it, is started again on the next port, and the server already
/// there is not taken for it.
#[tokio::test]
async fn a_server_whose_port_is_taken_is_started_on_another() {
    let dir = scratch::Dir::new("kashkeshet-kkt-taken");
    let serve = |db: &str| {
        let mut command = Command::new(KKT);
        command
            .arg("serve")
            .arg("--db")
            .arg(dir.join(db))
            .arg("--no-access-key")
            .own_home(&dir);
        command
    };
    let mut other = serving::start(serve("other.db")).await;
    let free = serving::free_port();

    let (mut child, bind) =
        serving::try_start_quiet(|_| serve("kkt.db"), [other.addr.port(), free])
            .await
            .expect("kkt should start on the second port");
    assert_eq!(bind, format!("127.0.0.1:{free}"));

    child.kill().await.expect("stop kkt");
    other.child.kill().await.expect("stop the other kkt");
}

/// A stand-in for a server that exits saying its address was in use, as kkt
/// serve says it, whatever the port; `start_quiet` passes `--bind <address>`
/// first, which the script reads as `$1`.
fn says_in_use() -> Command {
    let mut command = Command::new("sh");
    command.args([
        "-c",
        r#"echo "error: could not listen on $1: Address already in use (os error 98)" >&2; exit 1"#,
    ]);
    command
}

/// A server that says its address was in use is started again on the next
/// port, even when whatever held the port has let it go by the time it is
/// checked.
#[tokio::test]
async fn a_server_that_says_its_port_is_in_use_is_started_on_another() {
    let dir = scratch::Dir::new("kashkeshet-kkt-in-use");
    let mut tries = 0;
    let make = |_: &str| {
        tries += 1;
        if tries == 1 {
            return says_in_use();
        }
        let mut command = Command::new(KKT);
        command
            .arg("serve")
            .arg("--db")
            .arg(dir.join("kkt.db"))
            .arg("--no-access-key")
            .own_home(&dir);
        command
    };
    // Both ports are free: the first one's "in use" is all there is to go on.
    let (first, second) = (serving::free_port(), serving::free_port());

    let (mut child, bind) = serving::try_start_quiet(make, [first, second])
        .await
        .expect("kkt should start on the second port");
    assert_eq!(bind, format!("127.0.0.1:{second}"));

    child.kill().await.expect("stop kkt");
}

/// A server that says its address is in use on every port tried still fails
/// the test, with what it said, so a server that cannot listen anywhere is
/// not hidden by the retries.
#[tokio::test]
async fn a_server_in_use_on_every_port_says_why() {
    let ports = [serving::free_port(), serving::free_port()];

    let Err(failure) = serving::try_start_quiet(|_| says_in_use(), ports).await else {
        panic!("the stand-in should not have started");
    };
    assert!(
        failure.contains("could not listen on any port it tried"),
        "{failure}"
    );
    for port in ports {
        assert!(
            failure.contains(&format!(
                "could not listen on 127.0.0.1:{port}: Address already in use"
            )),
            "{failure}"
        );
    }
}

/// An unlistened test address comes from below the OS ephemeral port range,
/// so no parallel `127.0.0.1:0` listener or outbound connection can take it
/// while a command probes it (#758).
#[test]
fn an_unlistened_address_refuses_connections_outside_the_ephemeral_range() {
    let addr = serving::unlistened_addr();
    assert_eq!(addr.ip(), std::net::IpAddr::from([127, 0, 0, 1]));
    assert!(
        addr.port() > 0 && addr.port() < 1024,
        "expected a system port below the ephemeral range, got {addr}"
    );

    let held: Vec<_> = (0..128)
        .map(|_| std::net::TcpListener::bind("127.0.0.1:0").expect("ephemeral bind"))
        .collect();
    for listener in &held {
        assert_ne!(
            listener.local_addr().expect("listener address").port(),
            addr.port()
        );
    }
    let refused =
        std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(200))
            .expect_err("nothing listens there");
    assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
}

/// When every port tried is held by another process, the failure keeps each
/// server's exit status and what it printed, not just the ports.
#[tokio::test]
async fn a_server_that_runs_out_of_ports_says_why() {
    let dir = scratch::Dir::new("kashkeshet-kkt-no-ports");
    let serve = |db: &str| {
        let mut command = Command::new(KKT);
        command
            .arg("serve")
            .arg("--db")
            .arg(dir.join(db))
            .arg("--no-access-key")
            .own_home(&dir);
        command
    };
    let mut other = serving::start(serve("other.db")).await;

    let Err(failure) = serving::try_start_quiet(|_| serve("kkt.db"), [other.addr.port()]).await
    else {
        panic!("kkt should not have started");
    };
    assert!(
        failure.contains("could not listen on any port it tried"),
        "{failure}"
    );
    assert!(failure.contains("exit status: 1"), "{failure}");
    assert!(
        failure.contains(&format!("could not listen on {}:", other.bind())),
        "{failure}"
    );

    other.child.kill().await.expect("stop the other kkt");
}

/// A server that fails for a reason other than its port is reported as it
/// is, even when another process holds the port, and no other port is
/// tried.
#[tokio::test]
async fn a_failure_on_a_taken_port_is_not_taken_for_the_port() {
    let dir = scratch::Dir::new("kashkeshet-kkt-taken-fails");
    let mut other = {
        let mut command = Command::new(KKT);
        command
            .arg("serve")
            .arg("--db")
            .arg(dir.join("other.db"))
            .arg("--no-access-key")
            .own_home(&dir);
        serving::start(command).await
    };
    let bad = || {
        let mut command = Command::new(KKT);
        command
            .arg("serve")
            .arg("--db")
            .arg(dir.join("kkt.db"))
            .args(["--no-access-key", "--allow-host", "http://bad.example"])
            .own_home(&dir);
        command
    };
    let free = serving::free_port();

    let Err(failure) = serving::try_start_quiet(|_| bad(), [other.addr.port(), free]).await else {
        panic!("kkt should not have started");
    };
    assert!(failure.contains("kkt exited before listening"), "{failure}");
    assert!(failure.contains("invalid setting: allow_host"), "{failure}");
    assert!(failure.contains(&other.bind()), "{failure}");
    assert!(!failure.contains(&format!("127.0.0.1:{free}")), "{failure}");

    other.child.kill().await.expect("stop the other kkt");
}

/// A server that exits before listening fails the test with its exit status
/// and what it printed to standard error, so the failure says why.
#[tokio::test]
async fn a_server_that_exits_before_listening_says_why() {
    let dir = scratch::Dir::new("kashkeshet-kkt-exits");
    let mut command = Command::new(KKT);
    command
        .arg("serve")
        .arg("--db")
        .arg(dir.join("kkt.db"))
        .args(["--no-access-key", "--allow-host", "http://bad.example"])
        .own_home(&dir);
    let Err(failure) = serving::try_start(command).await else {
        panic!("kkt should not have started");
    };
    assert!(failure.contains("kkt exited before listening"), "{failure}");
    assert!(failure.contains("exit status: 1"), "{failure}");
    assert!(failure.contains("invalid setting: allow_host"), "{failure}");
}

#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The program itself: its options, its logs, how it stops.

mod support;

use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use deceneo_sim::{Authority, Usage};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use serde_json::Value;
use support::*;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, Command};
use tokio::task::JoinSet;
use tokio::time::sleep;

fn program(options: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_deceneo-dashboard"));
    command
        .args(options)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

async fn run(options: &[&str]) -> (Option<i32>, String, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = within(program(options).output()).await.unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (status.code(), text(stdout), text(stderr))
}

#[tokio::test]
async fn it_works_and_stops_on_sigterm_without_telling_the_token() {
    // It refuses the token, then it goes: what is logged of that must not hold
    // the token either.
    let gateway = FakeGateway::start(|path| match path {
        "/healthz" => all_well(path),
        _ => refusal(401, "invalid_token"),
    })
    .await;
    let token = TokenFile::new();
    let address = gateway.address.to_string();
    let mut dashboard = program(&[
        "--listen",
        "127.0.0.1:0",
        "--gateway",
        &address,
        "--token-file",
        token.0.to_str().unwrap(),
    ])
    .spawn()
    .unwrap();
    let mut stderr = BufReader::new(dashboard.stderr.take().unwrap());
    let mut log = String::new();
    within(stderr.read_line(&mut log)).await.unwrap();
    let started: Value = serde_json::from_str(&log).unwrap();
    let started = &started["fields"];
    assert_eq!(started["message"], "dashboard started");
    assert_eq!(started["version"], env!("CARGO_PKG_VERSION"));
    let listen = started["listen"].as_str().unwrap().parse().unwrap();

    let get = |path: &str| format!("GET {path} HTTP/1.1\r\nHost: {listen}\r\n");
    let mut answers = Vec::new();
    for path in ["/", "/app.js", "/style.css", "/api/overview", "/nothing"] {
        answers.push(ask(listen, &get(path)).await);
    }
    let overview: Value = serde_json::from_str(&answers[3].body).unwrap();
    assert_eq!(overview["errors"]["nodes"], "invalid_token", "{overview}");
    drop(gateway);
    // Twice the same trouble is one line in the log.
    for _ in 0..2 {
        sleep(Duration::from_millis(1100)).await;
        answers.push(ask(listen, &get("/api/overview")).await);
    }
    assert!(answers.last().unwrap().body.contains("unreachable"));

    let pid = dashboard.id().unwrap().to_string();
    let killed = Command::new("kill").args(["-TERM", &pid]).status();
    assert!(killed.await.unwrap().success());
    let status = within(dashboard.wait()).await.unwrap();
    assert!(status.success(), "{status}");
    within(stderr.read_to_string(&mut log)).await.unwrap();
    let mut printed = String::new();
    let mut stdout = dashboard.stdout.take().unwrap();
    within(stdout.read_to_string(&mut printed)).await.unwrap();
    assert_eq!(printed, "");

    let messages: Vec<String> = log
        .lines()
        .map(|line| {
            let line: Value = serde_json::from_str(line).expect(line);
            line["fields"]["message"].as_str().unwrap().to_owned()
        })
        .collect();
    let trouble = "the gateway does not answer everything";
    let expected = ["dashboard started", trouble, trouble, "dashboard stopped"];
    assert_eq!(messages, expected, "{log}");
    assert!(!log.contains(TOKEN), "{log}");
    for answer in answers {
        assert!(!answer.head.contains(TOKEN), "{answer:?}");
        assert!(!answer.body.contains(TOKEN), "{answer:?}");
    }
}

#[tokio::test]
async fn an_address_others_can_reach_is_refused() {
    let token = TokenFile::new();
    let file = token.0.to_str().unwrap();
    let options = ["--token-file", file, "--listen", "0.0.0.0:0"];
    let (code, out, err) = run(&options).await;
    assert_eq!((code, out.as_str()), (Some(2), ""));
    let missing = "Missing: --certificate, --key, --password-file, --name";
    assert!(err.contains(missing), "{err}");
    let options = ["--token-file", file, "--gateway", "192.0.2.10:7080"];
    let (code, _, err) = run(&options).await;
    assert_eq!(code, Some(2));
    assert!(err.contains("the token travels in clear"), "{err}");
}

#[tokio::test]
async fn a_token_it_cannot_use_ends_it_without_repeating_it() {
    let (code, _, err) = run(&[]).await;
    assert_eq!(code, Some(2));
    assert!(err.contains("--token-file"), "{err}");
    for (text, mode, reason) in [
        (TOKEN, 0o644, "others can use it"),
        ("", 0o600, "is empty"),
        ("sentinel\nin two lines", 0o600, "does not hold a token"),
    ] {
        let token = TokenFile::holding(text, mode);
        let options = [
            "--listen",
            "127.0.0.1:0",
            "--token-file",
            token.0.to_str().unwrap(),
        ];
        let (code, _, err) = run(&options).await;
        assert_eq!(code, Some(1), "{err}");
        assert!(err.contains(reason), "{err}");
        assert!(!err.contains("sentinel"), "{err}");
        serde_json::from_str::<Value>(&err).expect(&err);
    }
    let nowhere = ["--listen", "127.0.0.1:0", "--token-file", "/nowhere/token"];
    let (code, _, err) = run(&nowhere).await;
    assert_eq!(code, Some(1));
    assert!(err.contains("cannot read /nowhere/token"), "{err}");
}

#[tokio::test]
async fn it_says_what_it_is() {
    let (code, help, _) = run(&["--help"]).await;
    assert_eq!(code, Some(0));
    for said in [
        "127.0.0.1:7090",
        "127.0.0.1:7080",
        "--token-file",
        "SSH tunnel",
        "--password-file",
        "set-password",
    ] {
        assert!(help.contains(said), "{help}");
    }
    let (_, version, _) = run(&["--version"]).await;
    assert!(version.contains(env!("CARGO_PKG_VERSION")), "{version}");
}

// The network way.

/// The program on the network, and its log until it says where it listens.
async fn on_the_network(files: &Files) -> (Child, SocketAddr, BufReader<ChildStderr>, String) {
    let options = files.options();
    let mut options: Vec<&str> = options.iter().map(String::as_str).collect();
    // Of all of this machine, as it would be installed.
    options.extend(["--listen", "0.0.0.0:0", "--gateway", NOWHERE]);
    let mut dashboard = program(&options).spawn().unwrap();
    let mut stderr = BufReader::new(dashboard.stderr.take().unwrap());
    let mut log = String::new();
    within(stderr.read_line(&mut log)).await.unwrap();
    let started: Value = serde_json::from_str(&log).expect(&log);
    let listen: SocketAddr = started["fields"]["listen"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let address = SocketAddr::from((OWNER, listen.port()));
    (dashboard, address, stderr, log)
}

async fn stop(mut dashboard: Child, mut stderr: BufReader<ChildStderr>, log: &mut String) {
    let pid = dashboard.id().unwrap().to_string();
    let killed = Command::new("kill").args(["-TERM", &pid]).status();
    assert!(killed.await.unwrap().success());
    assert!(within(dashboard.wait()).await.unwrap().success());
    within(stderr.read_to_string(log)).await.unwrap();
}

fn visitor(address: SocketAddr, from: Ipv4Addr, files: &Files) -> Visitor {
    Visitor {
        address,
        from,
        trust: files.trust.clone(),
        cookie: None,
    }
}

/// Each of the four missing in turn, and also on loopback.
#[tokio::test]
async fn it_does_not_start_half_way() {
    let files = Files::new();
    let options = files.options();
    for missing in ["--certificate", "--key", "--password-file", "--name"] {
        for listen in ["0.0.0.0:0", "127.0.0.1:0"] {
            let mut given = vec!["--listen", listen];
            for pair in options.chunks(2) {
                if pair[0] != missing {
                    given.extend(pair.iter().map(String::as_str));
                }
            }
            let (code, out, err) = run(&given).await;
            assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
            assert!(err.contains(&format!("Missing: {missing}\n")), "{err}");
        }
    }
}

#[tokio::test]
async fn a_file_it_cannot_use_ends_it_without_repeating_it() {
    let other = Authority::new("other").issue(&NAMES, Usage::Server);
    let weak = password_hash().replace("m=65536", "m=1024");
    let huge = password_hash().replace("m=65536", "m=4194304");
    let other_kind = password_hash().replace("argon2id", "argon2i");
    let cases: [(&str, &str, u32, &str); 10] = [
        ("--certificate", "sentinel", 0o644, "no certificate in"),
        ("--key", "sentinel", 0o600, "no usable private key in"),
        ("--key", &other.key, 0o644, "others can use it"),
        ("--key", &other.key, 0o600, "do not go together"),
        ("--password-file", "", 0o600, "is empty"),
        (
            "--password-file",
            password_hash(),
            0o644,
            "others can use it",
        ),
        // In clear, by mistake.
        (
            "--password-file",
            "sentinel password",
            0o600,
            "make it again",
        ),
        ("--password-file", &weak, 0o600, "make it again"),
        ("--password-file", &huge, 0o600, "make it again"),
        ("--password-file", &other_kind, 0o600, "make it again"),
    ];
    for (option, text, mode, reason) in cases {
        let files = Files::new();
        let bad = TokenFile::holding(text, mode);
        let mut options = files.options();
        let index = options.iter().position(|it| it == option).unwrap();
        options[index + 1] = bad.0.to_str().unwrap().to_owned();
        let mut options: Vec<&str> = options.iter().map(String::as_str).collect();
        options.extend(["--listen", "127.0.0.1:0"]);
        let (code, _, err) = run(&options).await;
        assert_eq!(code, Some(1), "{err}");
        assert!(err.contains(reason), "{option}: {err}");
        for secret in ["sentinel", "$argon2", "PRIVATE"] {
            assert!(!err.contains(secret), "{option}: {err}");
        }
        serde_json::from_str::<Value>(&err).expect(&err);
    }
}

#[tokio::test]
async fn the_log_says_who_came_and_no_secret() {
    let files = Files::new();
    let (dashboard, address, stderr, mut log) = on_the_network(&files).await;
    let mut owner = visitor(address, OWNER, &files);
    let guesser = visitor(address, OTHER, &files);
    owner.sign_in().await;
    assert!(owner.is_in().await);
    for _ in 0..6 {
        guesser.type_in("sentinel of a guess").await;
    }
    // A bad request, and one that is not TLS.
    guesser.post("/sign-in", &"sentinel".repeat(1000)).await;
    let answer = ask(address, "GET /sentinel HTTP/1.1\r\nHost: sentinel\r\n");
    let _ = tokio::spawn(answer).await;
    let cookie = owner.cookie.clone().unwrap();
    assert_eq!(owner.post("/sign-out", "").await.status, 303);
    stop(dashboard, stderr, &mut log).await;

    let lines: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).expect(line))
        .collect();
    let said = |message: &str, address: &str| {
        let is_it = |line: &&Value| {
            let fields = &line["fields"];
            fields["message"] == message && fields["address"] == address
        };
        lines.iter().filter(is_it).count()
    };
    assert_eq!(said("signed in", "127.0.0.1"), 1, "{log}");
    assert_eq!(said("wrong password", "127.0.0.2"), 5, "{log}");
    let locked = "too many wrong passwords: this address has to wait";
    assert_eq!(said(locked, "127.0.0.2"), 1, "{log}");
    assert_eq!(said("signed out", "127.0.0.1"), 1, "{log}");
    assert_eq!(said("connection refused", "127.0.0.1"), 1, "{log}");
    let key = fs::read_to_string(&files.key.0).unwrap();
    let key = key.lines().nth(1).unwrap();
    let session = cookie.split_once('=').unwrap().1;
    for secret in ["sentinel", TOKEN, session, key, "$argon2", "PRIVATE"] {
        assert!(!log.contains(secret), "{secret}: {log}");
    }
}

/// Whoever finds the page closed to him has to find out why, also while it lasts.
#[tokio::test]
async fn a_flood_of_connections_is_in_the_log_while_it_lasts() {
    let files = Files::new();
    let (dashboard, address, mut stderr, mut log) = on_the_network(&files).await;
    let hostile = visitor(address, OTHER, &files);
    let mut silent = Vec::new();
    // 16 have a place.
    for _ in 0..16 + 12 {
        silent.push(hostile.connect().await);
    }
    let mut lines = Vec::new();
    for count in [1, 10] {
        let mut line = String::new();
        within(stderr.read_line(&mut line)).await.unwrap();
        for part in [
            "too many connections",
            "\"closed_address\":\"127.0.0.2\"",
            &format!("\"count\":{count}"),
        ] {
            assert!(line.contains(part), "{line}");
        }
        lines.push(line);
    }
    drop(silent);
    stop(dashboard, stderr, &mut log).await;
    assert!(!log.contains("too many connections"), "{log}");
}

/// The most memory the program has had, in MiB.
fn peak(dashboard: &Child) -> u64 {
    let status = format!("/proc/{}/status", dashboard.id().unwrap());
    let status = fs::read_to_string(status).unwrap();
    let line = status.lines().find_map(|line| line.strip_prefix("VmHWM:"));
    let kib = line.unwrap().trim().trim_end_matches(" kB");
    kib.parse::<u64>().unwrap() / 1024
}

/// Each from an address of its own, so that none is stopped before.
#[tokio::test]
async fn a_hundred_sign_ins_together_do_not_take_the_memory() {
    let files = Files::new();
    let (dashboard, address, stderr, mut log) = on_the_network(&files).await;
    let before = peak(&dashboard);
    let mut guessers = JoinSet::new();
    for n in 1..=100 {
        let guesser = visitor(address, Ipv4Addr::new(127, 0, 6, n), &files);
        guessers.spawn(async move { guesser.type_in("not this one").await.status });
    }
    let answers = within(guessers.join_all()).await;
    assert!(answers.iter().all(|status| [401, 503].contains(status)));
    assert!(answers.contains(&401));
    // One hash takes 64 MiB: there have been two, and never more.
    let after = peak(&dashboard);
    assert!(
        after > before + 60 && after < before + 160,
        "{before}, {after} MiB"
    );

    let mut owner = visitor(address, OWNER, &files);
    let mut answer = owner.type_in(PASSWORD).await;
    for _ in 0..5 {
        if answer.status == 503 {
            sleep(Duration::from_millis(500)).await;
            answer = owner.type_in(PASSWORD).await;
        }
    }
    owner.cookie = Some(answer.session());
    assert!(owner.is_in().await, "{answer:?}");
    stop(dashboard, stderr, &mut log).await;
}

// The password.

/// Runs `set-password` at a terminal, and types a line at each question. Returns
/// how it ends and everything that was on the screen.
fn at_a_terminal(file: &Path, lines: &[&str]) -> (Option<i32>, String) {
    let terminal = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&terminal).unwrap();
    unlockpt(&terminal).unwrap();
    let name = ptsname(&terminal, Vec::new()).unwrap();
    let open = || {
        let name = Path::new(name.to_str().unwrap());
        fs::File::options()
            .read(true)
            .write(true)
            .open(name)
            .unwrap()
    };
    let mut program = std::process::Command::new(env!("CARGO_BIN_EXE_deceneo-dashboard"))
        .arg("set-password")
        .arg(file)
        .stdin(open())
        .stdout(open())
        .stderr(open())
        .spawn()
        .unwrap();
    let mut keyboard = fs::File::from(terminal);
    let mut screen = keyboard.try_clone().unwrap();
    let (shown, showing) = mpsc::channel();
    std::thread::spawn(move || {
        let mut some = [0; 1024];
        // An error when the program is gone.
        while let Ok(length @ 1..) = screen.read(&mut some) {
            let _ = shown.send(String::from_utf8_lossy(&some[..length]).into_owned());
        }
    });
    let mut said = String::new();
    for (line, question) in lines.iter().zip(["characters: ", "Once more: "]) {
        while !said.ends_with(question) {
            said += &showing.recv_timeout(WAIT).expect(&said);
        }
        keyboard.write_all(line.as_bytes()).unwrap();
        keyboard.write_all(b"\n").unwrap();
    }
    while let Ok(more) = showing.recv_timeout(WAIT) {
        said += &more;
    }
    // One that still asks would wait for ever. For one that has ended it is nothing.
    let _ = program.kill();
    (program.wait().unwrap().code(), said)
}

fn mode_of(file: &Path) -> u32 {
    fs::metadata(file).unwrap().permissions().mode() & 0o7777
}

#[test]
fn the_password_is_asked_for_twice_and_never_shown() {
    let directory = TokenFile::holding("", 0o600).0.with_extension("d");
    fs::create_dir(&directory).unwrap();
    let file = directory.join("password");
    let (code, screen) = at_a_terminal(&file, &["sentinel uno due", "sentinel uno due"]);
    assert_eq!(code, Some(0), "{screen}");
    assert!(!screen.contains("sentinel"), "{screen}");
    let first = fs::read_to_string(&file).unwrap();
    assert!(
        first.starts_with("$argon2id$v=19$m=65536,t=3,p=1$"),
        "{first}"
    );
    assert_eq!(mode_of(&file), 0o600);
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);

    // What is wrong changes nothing, and is said.
    for (lines, reason) in [
        (
            &["sentinel uno due", "sentinel uno tre"][..],
            "not the same",
        ),
        (&["sentinel"], "shorter than 12"),
        (&["sentinel \u{1b}[D uno due"], "not a character"),
    ] {
        let (code, screen) = at_a_terminal(&file, lines);
        assert_eq!(code, Some(1), "{screen}");
        assert!(screen.contains(reason), "{screen}");
        assert!(!screen.contains("sentinel"), "{screen}");
        assert_eq!(fs::read_to_string(&file).unwrap(), first);
    }

    // A new one takes the place of the old one: another file with its name, so
    // that whoever has the old one open still has it whole.
    let old = fs::metadata(&file).unwrap().ino();
    let (code, _) = at_a_terminal(&file, &["another sentinel", "another sentinel"]);
    assert_eq!(code, Some(0));
    assert_ne!(fs::read_to_string(&file).unwrap(), first);
    assert_ne!(fs::metadata(&file).unwrap().ino(), old);
    assert_eq!(mode_of(&file), 0o600);
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);

    // Where it cannot write it says so before it asks.
    let (code, screen) = at_a_terminal(&directory.join("missing/password"), &[]);
    assert_eq!(code, Some(1), "{screen}");
    assert!(screen.contains("cannot write"), "{screen}");
    assert!(!screen.contains("characters"), "{screen}");

    // Those that the program sends here to be made again: a hash of another kind,
    // an empty file, one that everybody can read.
    let weak = first.replace("m=65536", "m=1024");
    for (text, mode) in [(weak.as_str(), 0o600), ("", 0o600), (first.as_str(), 0o644)] {
        fs::write(&file, text).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
        let (code, screen) = at_a_terminal(&file, &["another sentinel", "another sentinel"]);
        assert_eq!(code, Some(0), "{screen}");
        let new = fs::read_to_string(&file).unwrap();
        assert!(new.contains("m=65536") && new != first, "{new}");
        assert_eq!(mode_of(&file), 0o600);
    }

    // A slip in the name does not cost the token.
    let token = directory.join("control.token");
    fs::write(&token, TOKEN).unwrap();
    fs::set_permissions(&token, fs::Permissions::from_mode(0o640)).unwrap();
    let (code, screen) = at_a_terminal(&token, &[]);
    assert_eq!(code, Some(1), "{screen}");
    assert!(screen.contains("holds something else"), "{screen}");
    assert_eq!(fs::read_to_string(&token).unwrap(), TOKEN);
    fs::remove_dir_all(&directory).unwrap();
}

#[tokio::test]
async fn the_password_is_not_taken_from_another_program() {
    let file = std::env::temp_dir().join(format!("deceneo-no-password-{}", std::process::id()));
    // `run` gives it no terminal.
    let (code, out, err) = run(&["set-password", file.to_str().unwrap()]).await;
    assert_eq!((code, out.as_str()), (Some(1), ""));
    assert!(err.contains("at a terminal"), "{err}");
    assert!(!file.exists());
}

/// For a script that installs: only if it says so, and judged like the others.
#[tokio::test]
async fn a_script_gives_the_password_with_an_option() {
    let name = format!("deceneo-script-password-{}", std::process::id());
    let file = std::env::temp_dir().join(name);
    let given = |typed: &'static str| {
        let mut set = program(&["set-password", file.to_str().unwrap(), "--stdin"]);
        async move {
            let mut set = set.stdin(Stdio::piped()).spawn().unwrap();
            let mut stdin = set.stdin.take().unwrap();
            stdin.write_all(typed.as_bytes()).await.unwrap();
            drop(stdin);
            let output = within(set.wait_with_output()).await.unwrap();
            let said = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
            assert!(!said.contains("sentinel"), "{said}");
            (output.status.code(), said)
        }
    };
    for (typed, reason) in [
        ("", "no password"),
        ("\n", "12 characters"),
        ("sentinel\n", "12 characters"),
        ("sentinel uno due\nsentinel uno tre\n", "one line"),
        ("sentinel \u{1b}[D uno due\n", "not a character"),
    ] {
        let (code, said) = given(typed).await;
        assert_eq!(code, Some(1), "{said}");
        assert!(said.contains(reason), "{reason}: {said}");
        assert!(!file.exists());
    }
    // With the end of the line or without it: the same password.
    for typed in ["sentinel uno due\n", "sentinel uno due"] {
        let (code, said) = given(typed).await;
        assert_eq!(code, Some(0), "{said}");
        assert_eq!(mode_of(&file), 0o600);
        let mut files = Files::new();
        fs::write(&files.password.0, fs::read(&file).unwrap()).unwrap();
        files.token = TokenFile::new();
        let (dashboard, address, stderr, mut log) = on_the_network(&files).await;
        let owner = visitor(address, OWNER, &files);
        assert_eq!(owner.type_in("sentinel uno due").await.status, 303);
        stop(dashboard, stderr, &mut log).await;
    }
    fs::remove_file(&file).unwrap();
}

/// What it writes is what the page takes.
#[tokio::test]
async fn the_password_that_was_set_opens_the_page() {
    let mut files = Files::new();
    let file = files.password.0.clone();
    let typed = "sentinel due & \u{f2}tto";
    let (code, screen) = tokio::task::spawn_blocking(move || at_a_terminal(&file, &[typed, typed]))
        .await
        .unwrap();
    assert_eq!(code, Some(0), "{screen}");
    files.token = TokenFile::new();
    let (dashboard, address, stderr, mut log) = on_the_network(&files).await;
    let owner = visitor(address, OWNER, &files);
    assert_eq!(owner.type_in(PASSWORD).await.status, 401);
    assert_eq!(owner.type_in(typed).await.status, 303);
    stop(dashboard, stderr, &mut log).await;
    assert!(!log.contains("sentinel"), "{log}");
}

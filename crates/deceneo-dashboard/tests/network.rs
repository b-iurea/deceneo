#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The dashboard on the network: over real TLS, who gets in and who does not.

mod support;

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use deceneo_dashboard::Limits;
use serde_json::Value;
use support::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time::sleep;

const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(60 * 60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Nothing of the gateway, of the program, or of the page behind the sign-in.
fn tells_nothing(answer: &Answer) {
    let text = format!("{}\n{}", answer.head, answer.body);
    for secret in [
        "node-a",
        TOKEN,
        env!("CARGO_PKG_VERSION"),
        "Now",
        "overview",
    ] {
        assert!(!text.contains(secret), "{secret}: {answer:?}");
    }
}

#[tokio::test]
async fn without_signing_in_there_is_only_the_sign_in() {
    let gateway = FakeGateway::start(all_well).await;
    let house = House::before(&gateway.address.to_string()).await;
    let mut visitor = house.visitor(OWNER);
    let session = "__Host-deceneo";
    for cookie in [
        None,
        Some(format!("{session}=")),
        Some(format!("{session}={}", "A".repeat(43))),
        Some(format!("{session}; deceneo=x; {session}=\"\"")),
    ] {
        visitor.cookie = cookie;
        for path in [
            "/",
            "/app.js",
            "/api/overview",
            "/api/overview?x=/sign-in",
            "/api/overview/../sign-in",
            "/sign-in/",
            "/sign-in/../api/overview",
            "//sign-in",
            "/%73ign-in",
            "/index.html",
            "/healthz",
            "/control/v1/nodes",
            "/nothing",
        ] {
            for method in [
                "GET", "HEAD", "POST", "PUT", "DELETE", "OPTIONS", "PATCH", "TRACE",
            ] {
                let answer = visitor.ask(method, path).await;
                let to_sign_in = path == "/" && ["GET", "HEAD"].contains(&method);
                let expected = if to_sign_in { 303 } else { 401 };
                assert_eq!(answer.status, expected, "{method} {path}");
                assert_eq!(answer.body, "", "{method} {path}");
                let location = answer.header("location");
                assert_eq!(location, to_sign_in.then_some("/sign-in"));
                tells_nothing(&answer);
            }
        }
        for method in ["PUT", "DELETE", "OPTIONS"] {
            for path in ["/sign-in", "/sign-out", "/style.css"] {
                assert_eq!(visitor.ask(method, path).await.status, 401);
            }
        }
        let page = visitor.get("/sign-in").await;
        assert_eq!(page.status, 200);
        tells_nothing(&page);
        assert_eq!(visitor.get("/style.css").await.status, 200);
    }
    assert_eq!(gateway.asked(), []);
}

#[tokio::test]
async fn the_right_password_opens_the_page_and_a_wrong_one_does_not() {
    let gateway = FakeGateway::start(all_well).await;
    let house = House::before(&gateway.address.to_string()).await;
    let mut owner = house.visitor(OWNER);
    let page = owner.get("/sign-in").await;
    assert!(page.body.contains(r#"autocomplete="current-password""#));
    assert!(!page.body.contains("Wrong password"), "{page:?}");

    // Whatever is wrong with it, the answer is the same.
    let mut answers = Vec::new();
    for body in [
        form("the wrong password"),
        "password=".to_owned(),
        "another=field".to_owned(),
        form(&"x".repeat(1024)),
    ] {
        // Each from its own address: none has to wait.
        let from = Ipv4Addr::new(127, 0, 1, 1 + u8::try_from(answers.len()).unwrap());
        let answer = house.visitor(from).post("/sign-in", &body).await;
        assert_eq!(answer.status, 401, "{answer:?}");
        assert_eq!(answer.cookie, "");
        assert!(answer.body.contains("Wrong password."), "{answer:?}");
        tells_nothing(&answer);
        answers.push(answer.body);
    }
    answers.dedup();
    assert_eq!(answers.len(), 1);

    let answer = owner.type_in(PASSWORD).await;
    assert_eq!((answer.status, answer.body.as_str()), (303, ""));
    assert_eq!(answer.header("location"), Some("/"));
    let (cookie, attributes) = answer.cookie.split_once("; ").unwrap();
    let token = cookie.strip_prefix("__Host-deceneo=").unwrap();
    // 256 bits in base64.
    assert_eq!(token.len(), 43, "{cookie}");
    assert_eq!(
        attributes,
        "Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=604800"
    );

    owner.cookie = Some(cookie.to_owned());
    let page = owner.get("/").await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains("Now") && page.body.contains("Sign out"));
    assert_eq!(owner.get("/app.js").await.status, 200);
    let overview = owner.get("/api/overview").await;
    let overview: Value = serde_json::from_str(&overview.body).unwrap();
    assert_eq!(overview["nodes"][0]["id"], "node-a");
    // As in the other way, once inside.
    assert_eq!(owner.get("/nothing").await.status, 404);
    assert_eq!(owner.ask("POST", "/api/overview").await.status, 405);
    let again = owner.get("/sign-in").await;
    assert_eq!((again.status, again.header("location")), (303, Some("/")));
    // With other cookies of the same address around it.
    owner.cookie = Some(format!("theme=dark; {cookie}; __Host-deceneo=other"));
    assert!(owner.is_in().await);
}

#[tokio::test]
async fn signing_out_ends_this_session_and_no_other() {
    let house = House::before(NOWHERE).await;
    let (mut one, mut other) = (house.visitor(OWNER), house.visitor(OTHER));
    one.sign_in().await;
    other.sign_in().await;
    assert_ne!(one.cookie, other.cookie);
    let answer = one.post("/sign-out", "").await;
    assert_eq!(answer.status, 303);
    assert_eq!(answer.header("location"), Some("/sign-in"));
    assert_eq!(
        answer.cookie,
        "__Host-deceneo=; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=0"
    );
    // On the server too: the cookie is worth nothing, wherever it went.
    assert!(!one.is_in().await);
    assert!(other.is_in().await);
    // Again, by somebody who is not in any more: nothing breaks.
    assert_eq!(one.post("/sign-out", "").await.status, 303);
    // With a link nobody is signed out.
    assert_eq!(other.get("/sign-out").await.status, 405);
    assert!(other.is_in().await);

    // To sign in again leaves no old session behind.
    let before = other.clone();
    other.sign_in().await;
    assert!(other.is_in().await);
    assert!(!before.is_in().await);
}

#[tokio::test]
async fn a_session_ends_by_itself() {
    let house = House::before(NOWHERE).await;
    let mut owner = house.visitor(OWNER);
    owner.sign_in().await;
    house.clock.advance(DAY - MINUTE);
    assert!(owner.is_in().await);
    house.clock.advance(DAY);
    assert!(!owner.is_in().await);

    owner.sign_in().await;
    for _ in 0..13 {
        house.clock.advance(12 * HOUR);
        assert!(owner.is_in().await);
    }
    house.clock.advance(12 * HOUR);
    assert!(!owner.is_in().await);
}

#[tokio::test]
async fn a_restart_signs_everybody_out() {
    let house = House::before(NOWHERE).await;
    let mut owner = house.visitor(OWNER);
    owner.sign_in().await;
    let again = House::before(NOWHERE).await;
    let mut visitor = again.visitor(OWNER);
    visitor.cookie = owner.cookie.clone();
    assert!(!visitor.is_in().await);
    assert!(owner.is_in().await);
}

#[tokio::test]
async fn an_address_that_guesses_has_to_wait() {
    let house = House::before(NOWHERE).await;
    let (guesser, mut owner) = (house.visitor(OTHER), house.visitor(OWNER));
    for _ in 0..5 {
        assert_eq!(guesser.type_in("not this one").await.status, 401);
    }
    // Not even with the right one: it is not looked at.
    for password in ["not this one", PASSWORD] {
        let answer = guesser.type_in(password).await;
        assert_eq!(answer.status, 429, "{answer:?}");
        assert_eq!(answer.header("retry-after"), Some("60"));
        assert!(answer.body.contains("Try again in 1 minute."), "{answer:?}");
        assert_eq!(answer.cookie, "");
        tells_nothing(&answer);
    }
    owner.sign_in().await;

    house.clock.advance(MINUTE);
    assert_eq!(guesser.type_in("not this one").await.status, 401);
    let answer = guesser.type_in(PASSWORD).await;
    assert!(
        answer.body.contains("Try again in 2 minutes."),
        "{answer:?}"
    );
    house.clock.advance(Duration::from_secs(61));
    let answer = guesser.type_in(PASSWORD).await;
    assert!(answer.body.contains("Try again in 1 minute."), "{answer:?}");
    house.clock.advance(Duration::from_secs(59));
    assert_eq!(guesser.type_in(PASSWORD).await.status, 303);
    // From the beginning.
    assert_eq!(guesser.type_in("not this one").await.status, 401);
    // Who is in stays in, whatever others do.
    assert!(owner.is_in().await);
}

/// A browser that goes away before the answer has tried all the same.
#[tokio::test]
async fn hanging_up_does_not_hide_an_attempt() {
    let house = House::before(NOWHERE).await;
    let guesser = house.visitor(OTHER);
    let body = form("not this one");
    let head = post("/sign-in", &format!("https://{HOST}"), &body);
    for _ in 0..4 {
        assert_eq!(guesser.type_in("not this one").await.status, 401);
    }
    // One of these is enough: a machine that is busy may not read them all in
    // time.
    for _ in 0..10 {
        let mut stream = guesser.secure().await;
        let request = format!("{head}\r\n{body}");
        stream.write_all(request.as_bytes()).await.unwrap();
        sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(guesser.type_in(PASSWORD).await.status, 429);
}

#[tokio::test]
async fn many_addresses_that_guess_do_not_lock_the_owner_out() {
    let house = House::before(NOWHERE).await;
    let mut guessers = JoinSet::new();
    for n in 1..=30 {
        let guesser = house.visitor(Ipv4Addr::new(127, 0, 3, n));
        guessers.spawn(async move { guesser.type_in("not this one").await });
    }
    let answers = guessers.join_all().await;
    let refused: Vec<&Answer> = answers.iter().filter(|it| it.status != 401).collect();
    assert!(!refused.is_empty());
    for answer in refused {
        assert_eq!(answer.status, 503, "{answer:?}");
        assert!(answer.body.contains("Try again in a few seconds."));
        assert!(answer.header("retry-after").is_some());
    }
    house.clock.advance(Duration::from_secs(1));
    house.visitor(OWNER).sign_in().await;
}

/// A form of another site can make this browser send a request, not write its
/// `Origin`.
#[tokio::test]
async fn only_this_page_can_send_the_forms() {
    let house = House::before(NOWHERE).await;
    let mut owner = house.visitor(OWNER);
    owner.sign_in().await;
    let body = form(PASSWORD);
    let ours = format!("Origin: https://{HOST}\r\n");
    for origin in [
        "",
        "Origin: null\r\n",
        "Origin: \r\n",
        "Origin: https://evil.example\r\n",
        "Origin: http://dashboard.example:8443\r\n",
        "Origin: dashboard.example:8443\r\n",
        "Origin: https://dashboard.example:8443.evil.example\r\n",
        "Origin: https://dashboard.example.evil.example:8443\r\n",
        // Another program of the same machine, and another name of this one.
        "Origin: https://dashboard.example:3000\r\n",
        "Origin: https://dashboard.example\r\n",
        "Origin: https://192.0.2.10:8443\r\n",
        &format!("{ours}Origin: https://evil.example\r\n"),
    ] {
        for path in ["/sign-in", "/sign-out"] {
            let head = post(path, "", &body).replace("Origin: \r\n", origin);
            let answer = owner.send(&head, &body).await;
            assert_eq!(
                (answer.status, answer.cookie.as_str()),
                (403, ""),
                "{origin}"
            );
        }
    }
    // Still in, and none of them was an attempt.
    assert!(owner.is_in().await);
    owner.sign_in().await;
}

#[tokio::test]
async fn it_answers_to_its_names_alone() {
    let gateway = FakeGateway::start(all_well).await;
    let house = House::before(&gateway.address.to_string()).await;
    let mut owner = house.visitor(OWNER);
    owner.sign_in().await;
    let ask = async |target: &str, host: &str| {
        let head = format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n");
        owner.send(&head, "").await
    };
    for host in [
        "dashboard.example",
        "DASHBOARD.example:8443",
        "192.0.2.10:1",
    ] {
        assert_eq!(ask("/api/overview", host).await.status, 200, "{host}");
    }
    let real = house.address.to_string();
    for host in [
        "localhost",
        "localhost:8443",
        "127.0.0.1",
        &real,
        "[::1]:8443",
        "192.0.2.11:8443",
        "evil.example",
        "dashboard.example.evil.example",
        "dashboard.example.",
        "",
    ] {
        for path in ["/", "/sign-in", "/style.css", "/api/overview", "/nothing"] {
            let answer = ask(path, host).await;
            assert_eq!((answer.status, answer.body.as_str()), (421, ""), "{host}");
        }
    }
    // The name can also be in the first line, and then it is that one that counts.
    let elsewhere = ask("https://evil.example/api/overview", HOST).await;
    assert_eq!(elsewhere.status, 421);
    let here = ask(&format!("https://{HOST}/api/overview"), HOST).await;
    assert_eq!(here.status, 200);
}

#[tokio::test]
async fn without_tls_there_is_nothing() {
    let house = House::before(NOWHERE).await;
    let owner = house.visitor(OWNER);
    for path in ["/", "/sign-in", "/api/overview"] {
        let mut stream = owner.connect().await;
        let request = format!("GET {path} HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        let _ = within(stream.read_to_end(&mut answer)).await;
        // At most the alert of TLS that says no.
        assert!(answer.len() < 16, "{answer:?}");
        assert!(!answer.starts_with(b"HTTP"), "{answer:?}");
    }
    // Nor with a version of TLS from before 1.3.
    let output = tokio::process::Command::new("openssl")
        .args([
            "s_client",
            "-tls1_2",
            "-connect",
            &house.address.to_string(),
        ])
        .stdin(std::process::Stdio::null())
        .output();
    let output = within(output).await.unwrap();
    assert!(!output.status.success());
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("protocol version"), "{said}");
}

#[tokio::test]
async fn every_answer_says_what_the_browser_may_do_with_it() {
    let house = House::before(NOWHERE).await;
    let stranger = house.visitor(OTHER);
    let mut owner = house.visitor(OWNER);
    owner.sign_in().await;
    let misdirected = "GET / HTTP/1.1\r\nHost: evil.example\r\n";
    for (answer, status) in [
        (stranger.get("/").await, 303),
        (stranger.get("/sign-in").await, 200),
        (stranger.type_in("not this one").await, 401),
        (stranger.get("/api/overview").await, 401),
        (stranger.post("/sign-out", "").await, 303),
        (stranger.send(misdirected, "").await, 421),
        (owner.get("/").await, 200),
        (owner.get("/api/overview").await, 200),
        (owner.get("/nothing").await, 404),
    ] {
        assert_eq!(answer.status, status, "{answer:?}");
        for (name, value) in [
            (
                "content-security-policy",
                "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
                 img-src 'self' data:; base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
            ),
            ("x-content-type-options", "nosniff"),
            // With `no-referrer` a browser would send the forms with `Origin: null`.
            ("referrer-policy", "same-origin"),
            ("cache-control", "no-store"),
            ("cross-origin-resource-policy", "same-origin"),
        ] {
            assert_eq!(answer.header(name), Some(value), "{name}: {answer:?}");
        }
        assert!(!answer.head.contains("access-control"), "{answer:?}");
        assert!(!answer.head.contains("server:"), "{answer:?}");
    }
}

/// More connections than there is room for, from many addresses and from the one
/// of the owner too, that say nothing at any of the points where they could. The
/// numbers stay below the 1024 files that this process may open.
#[tokio::test]
async fn connections_that_say_nothing_do_not_shut_the_owner_out() {
    let house = House::before(NOWHERE).await;
    let mut silent = Vec::new();
    let mut encrypted = Vec::new();
    for n in 0..20 {
        let from = if n == 0 {
            OWNER
        } else {
            Ipv4Addr::new(127, 0, 4, n)
        };
        let visitor = house.visitor(from);
        for _ in 0..20 {
            silent.push(visitor.connect().await);
        }
        encrypted.push(visitor.secure().await);
    }
    let started = Instant::now();
    let mut owner = house.visitor(OWNER);
    owner.sign_in().await;
    assert!(owner.is_in().await);
    assert!(started.elapsed() < Duration::from_secs(5));
    // And they do not cut who is in: this connection stays while others come.
    let request = format!(
        "GET /style.css HTTP/1.1\r\nHost: {HOST}\r\nCookie: {}\r\n\r\n",
        owner.cookie.clone().unwrap()
    );
    let mut stream = owner.secure().await;
    let mut some = [0; 1024];
    stream.write_all(request.as_bytes()).await.unwrap();
    assert_ne!(within(stream.read(&mut some)).await.unwrap(), 0);
    for n in 0..150 {
        silent.push(house.visitor(Ipv4Addr::new(127, 0, 5, n)).connect().await);
        silent.push(house.visitor(OWNER).connect().await);
    }
    stream.write_all(request.as_bytes()).await.unwrap();
    assert_ne!(within(stream.read(&mut some)).await.unwrap(), 0);
}

/// While its password is being checked a connection is not closed to make room.
/// Afterwards, if the password was wrong, it is one like the others.
#[tokio::test]
async fn a_sign_in_under_way_keeps_its_place() {
    let limits = Limits {
        connections: 8,
        ..Limits::default()
    };
    let house = House::with(NOWHERE, Files::new(), limits).await;
    let origin = format!("https://{HOST}");
    let attempt = async |from, password| {
        let body = form(password);
        let request = format!("{}\r\n{body}", post("/sign-in", &origin, &body));
        let mut stream = house.visitor(from).secure().await;
        stream.write_all(request.as_bytes()).await.unwrap();
        stream
    };
    // Two are checked at a time: the owner, the last one, has to wait.
    let mut guessers = Vec::new();
    for n in 1..=5 {
        guessers.push(attempt(Ipv4Addr::new(127, 0, 7, n), "not this one").await);
    }
    let mut owner = attempt(OWNER, PASSWORD).await;
    sleep(Duration::from_millis(50)).await;
    let mut silent = Vec::new();
    for n in 0..30 {
        silent.push(house.visitor(Ipv4Addr::new(127, 0, 8, n)).connect().await);
    }
    let mut some = vec![0; 8 * 1024];
    let length = within(owner.read(&mut some)).await.unwrap_or(0);
    let answer = String::from_utf8_lossy(&some[..length]);
    assert!(answer.starts_with("HTTP/1.1 303"), "{answer}");
    for guesser in &mut guessers {
        let length = within(guesser.read(&mut some)).await.unwrap_or(0);
        let answer = String::from_utf8_lossy(&some[..length]);
        assert!(answer.starts_with("HTTP/1.1 401"), "{answer}");
    }
    // Before the 10 seconds after which any idle one would end.
    let started = Instant::now();
    for n in 0..30 {
        silent.push(house.visitor(Ipv4Addr::new(127, 0, 9, n)).connect().await);
    }
    for guesser in &mut guessers {
        while within(guesser.read(&mut some)).await.is_ok_and(|n| n > 0) {}
    }
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// A tab left open from before, that still has the session, types a wrong
/// password: its connection is still one of somebody who is in.
#[tokio::test]
async fn a_wrong_password_does_not_take_the_place_of_who_is_in() {
    let limits = Limits {
        connections: 4,
        ..Limits::default()
    };
    let house = House::with(NOWHERE, Files::new(), limits).await;
    let mut owner = house.visitor(OWNER);
    owner.sign_in().await;
    let cookie = owner.cookie.clone().unwrap();
    let body = form("not this one");
    let head = post("/sign-in", &format!("https://{HOST}"), &body);
    let mut tab = owner.secure().await;
    let request = format!("{head}Cookie: {cookie}\r\n\r\n{body}");
    tab.write_all(request.as_bytes()).await.unwrap();
    let mut some = vec![0; 8 * 1024];
    let length = within(tab.read(&mut some)).await.unwrap();
    let answer = String::from_utf8_lossy(&some[..length]);
    assert!(answer.starts_with("HTTP/1.1 401"), "{answer}");
    // Others fill the port, and the tab is the oldest of all.
    let mut silent = Vec::new();
    for n in 0..12 {
        silent.push(house.visitor(Ipv4Addr::new(127, 0, 10, n)).connect().await);
    }
    sleep(Duration::from_millis(200)).await;
    let request = format!("GET /style.css HTTP/1.1\r\nHost: {HOST}\r\nCookie: {cookie}\r\n\r\n");
    tab.write_all(request.as_bytes()).await.unwrap();
    let length = within(tab.read(&mut some)).await.unwrap_or(0);
    let answer = String::from_utf8_lossy(&some[..length]);
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
}

/// Each of them would hold its place for ever.
#[tokio::test]
async fn a_client_that_is_slow_is_cut_at_every_step() {
    let short = Duration::from_millis(300);
    let limits = Limits {
        handshake: short,
        headers: short,
        body: short,
        ..Limits::default()
    };
    let house = House::with(NOWHERE, Files::new(), limits).await;
    let owner = house.visitor(OWNER);
    let ends = async |stream: &mut dyn Reader| {
        let started = Instant::now();
        let mut answer = Vec::new();
        let _ = within(stream.read_to_end(&mut answer)).await;
        assert!(started.elapsed() < Duration::from_secs(3));
        String::from_utf8_lossy(&answer).into_owned()
    };
    // Nothing at all, then half of the greeting of TLS.
    assert_eq!(ends(&mut owner.connect().await).await, "");
    let mut stream = owner.connect().await;
    stream.write_all(b"\x16\x03\x01\x02\x00\x01").await.unwrap();
    assert_eq!(ends(&mut stream).await, "");
    // No request, and half a request.
    assert_eq!(ends(&mut owner.secure().await).await, "");
    let mut stream = owner.secure().await;
    stream.write_all(b"GET / HTTP/1.1\r\nHost: ").await.unwrap();
    let answer = ends(&mut stream).await;
    assert!(!answer.contains("200 OK"), "{answer}");
    // Half a form.
    let mut stream = owner.secure().await;
    let head = post("/sign-in", &format!("https://{HOST}"), &"x".repeat(40));
    let half = format!("{head}\r\npassword=");
    stream.write_all(half.as_bytes()).await.unwrap();
    let answer = ends(&mut stream).await;
    assert!(answer.starts_with("HTTP/1.1 408"), "{answer}");
}

/// Not even one that asks and is answered: a client that does not read would
/// look the same.
#[tokio::test]
async fn no_connection_lasts_for_ever() {
    let limits = Limits {
        connection: Duration::from_millis(500),
        ..Limits::default()
    };
    let house = House::with(NOWHERE, Files::new(), limits).await;
    let mut stream = house.visitor(OWNER).secure().await;
    let request = format!("GET /style.css HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
    let mut some = vec![0; 64 * 1024];
    let started = Instant::now();
    let mut answered = 0;
    while stream.write_all(request.as_bytes()).await.is_ok() {
        match within(stream.read(&mut some)).await {
            Ok(1..) => answered += 1,
            _ => break,
        }
        assert!(started.elapsed() < Duration::from_secs(5), "still there");
        sleep(Duration::from_millis(50)).await;
    }
    assert!(answered > 1 && started.elapsed() >= Duration::from_millis(500));
}

trait Reader: tokio::io::AsyncRead + Unpin + Send {}
impl<T: tokio::io::AsyncRead + Unpin + Send> Reader for T {}

#[tokio::test]
async fn a_form_has_a_size() {
    let house = House::before(NOWHERE).await;
    let owner = house.visitor(OWNER);
    // The longest password there can be fits, however it is written.
    let longest = format!("password={}", "%C3%B2".repeat(512));
    assert_eq!(owner.post("/sign-in", &longest).await.status, 401);
    let too_long = format!("password={}", "x".repeat(4096));
    assert_eq!(owner.post("/sign-in", &too_long).await.status, 413);
    // Without saying how long it is.
    let head = post("/sign-in", &format!("https://{HOST}"), "");
    let head = head.replace("Content-Length: 0", "Transfer-Encoding: chunked");
    let body = format!("2000\r\n{}\r\n0\r\n\r\n", "x".repeat(0x2000));
    assert_eq!(owner.send(&head, &body).await.status, 413);
}

#[tokio::test]
async fn it_stops_with_browsers_still_connected() {
    let mut house = House::before(NOWHERE).await;
    let mut owner = house.visitor(OWNER);
    owner.sign_in().await;
    let _silent = owner.connect().await;
    let _unused = owner.secure().await;
    house.shutdown.cancel();
    within(&mut house.task).await.unwrap().unwrap();
    assert!(TcpStream::connect(house.address).await.is_err());
}

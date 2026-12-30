#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Which signed commands run, and the journal that keeps them from running
//! twice.

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use deceneo_agent::commands::{Decision, Executor, Situation};
use deceneo_proto::{
    Action, Command, CommandStatus, ManualClock, Service, SignedCommand, UnixMs, sign,
};
use support::*;

const NOW: UnixMs = UnixMs(1_800_000_000_000);

struct Bench {
    dir: TempDir,
    power: Arc<FakePower>,
    executor: Executor,
}

impl Bench {
    fn new() -> Self {
        let dir = TempDir::new();
        let power = Arc::new(FakePower::default());
        let executor = executor(&dir, &power);
        Self {
            dir,
            power,
            executor,
        }
    }

    /// The agent starts again, with what is on the disk.
    fn restart(&mut self) {
        self.executor = executor(&self.dir, &self.power);
    }

    fn journal(&self) -> PathBuf {
        self.dir.path().join("commands.jsonl")
    }

    /// The journal, a line at a time.
    fn lines(&self) -> Vec<serde_json::Value> {
        fs::read_to_string(self.journal())
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn handle(&mut self, envelope: &SignedCommand) -> Decision {
        self.executor.handle(envelope, &idle())
    }

    /// The reason of a refusal, checking that it names the command.
    fn refusal(&mut self, envelope: &SignedCommand, id: &str, situation: &Situation) -> String {
        match self.executor.handle(envelope, situation) {
            Decision::Refused(update) => {
                assert_eq!(update.command_id, id);
                assert_eq!(update.status, CommandStatus::Rejected);
                update.message.expect("a refusal says why")
            }
            accepted => panic!("{accepted:?}"),
        }
    }
}

fn executor(dir: &TempDir, power: &Arc<FakePower>) -> Executor {
    let keys = BTreeMap::from([("operator".to_owned(), signing_key().verifying_key())]);
    let journal = dir.path().join("commands.jsonl");
    let clock = Arc::new(ManualClock::new(NOW));
    Executor::new(keys, node_id(), journal, power.clone(), clock)
}

/// A node that could go off now.
fn idle() -> Situation {
    Situation {
        in_flight: Some(0),
        wake_on_lan: Some(true),
        shutting_down: false,
    }
}

fn command(id: &str, action: Action) -> Command {
    Command {
        command_id: id.to_owned(),
        node_id: node_id(),
        issued_at: NOW,
        expires_at: UnixMs(NOW.0 + 300_000),
        action,
    }
}

fn signed(command: &Command) -> SignedCommand {
    sign(command, "operator", &signing_key())
}

fn restart(id: &str) -> SignedCommand {
    let service = Service::LlamaSwap;
    signed(&command(id, Action::RestartService { service }))
}

fn shutdown(id: &str, force: bool) -> SignedCommand {
    let reason = "maintenance".to_owned();
    signed(&command(id, Action::Shutdown { reason, force }))
}

fn accepted(decision: &Decision) -> bool {
    matches!(decision, Decision::Accepted { .. })
}

#[test]
fn a_good_command_is_accepted_and_its_outcome_written() {
    let mut bench = Bench::new();
    let Decision::Accepted { command_id, action } = bench.handle(&restart("c1")) else {
        panic!("refused");
    };
    assert_eq!(command_id, "c1");
    assert!(matches!(action, Action::RestartService { .. }));
    // On the disk before anybody has run it.
    let lines = bench.lines();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["id"], "c1");
    assert_eq!(lines[0]["action"], "restart_service");
    assert_eq!(lines[0]["outcome"], "started");

    let update = bench.executor.finish("c1", Ok(None));
    assert_eq!(update.command_id, "c1");
    assert_eq!(update.status, CommandStatus::Succeeded);
    let update = bench.executor.finish("c1", Err("no such unit".to_owned()));
    assert_eq!(update.status, CommandStatus::Failed);
    assert_eq!(update.message.as_deref(), Some("no such unit"));
    let lines = bench.lines();
    assert_eq!(lines[1]["id"], "c1");
    assert_eq!(lines[1]["action"], "restart_service");
    assert_eq!(lines[1]["outcome"], "succeeded");
    assert_eq!(lines[2]["outcome"], "failed");
}

#[test]
fn an_altered_command_is_refused() {
    let mut bench = Bench::new();
    let mut envelope = shutdown("c1", false);
    let mut payload = STANDARD.decode(&envelope.payload).unwrap();
    let text = String::from_utf8(payload.clone()).unwrap();
    payload = text
        .replace("\"force\":false", "\"force\":true ")
        .into_bytes();
    envelope.payload = STANDARD.encode(payload);
    let why = bench.refusal(&envelope, "c1", &idle());
    assert_eq!(why, "the signature does not match the payload");

    // By another key, or by a key this node has never heard of.
    let mut envelope = shutdown("c1", false);
    envelope.key_id = "stranger".to_owned();
    let why = bench.refusal(&envelope, "c1", &idle());
    assert_eq!(why, "the signing key is not trusted by this node");

    // Nothing was written, and the good one still runs.
    assert!(bench.lines().is_empty());
    assert!(accepted(&bench.handle(&shutdown("c1", false))));
}

#[test]
fn a_refusal_names_only_an_id_that_looks_like_one() {
    let mut bench = Bench::new();
    let mut envelope = shutdown("c1", false);
    for payload in [
        "{}",
        "not json",
        "{\"command_id\":7}",
        "{\"command_id\":\"a\\nb\"}",
    ] {
        envelope.payload = STANDARD.encode(payload);
        bench.refusal(&envelope, "unknown", &idle());
    }
    envelope.payload = "not base64".to_owned();
    bench.refusal(&envelope, "unknown", &idle());
    let long = format!("{{\"command_id\":\"{}\"}}", "x".repeat(129));
    envelope.payload = STANDARD.encode(long);
    bench.refusal(&envelope, "unknown", &idle());
}

#[test]
fn a_command_for_another_node_is_refused() {
    let mut bench = Bench::new();
    let mut other = command("c1", Action::CollectDiagnostics);
    other.node_id = deceneo_proto::NodeId::new("node-a").unwrap();
    let why = bench.refusal(&signed(&other), "c1", &idle());
    assert_eq!(why, "the command is addressed to another node");
}

#[test]
fn an_expired_command_is_refused() {
    let mut bench = Bench::new();
    let mut old = command("c1", Action::CollectDiagnostics);
    old.issued_at = UnixMs(NOW.0 - 300_001);
    old.expires_at = UnixMs(NOW.0 - 1);
    let why = bench.refusal(&signed(&old), "c1", &idle());
    assert_eq!(why, "the command has expired");
}

#[test]
fn a_command_runs_once_even_after_a_restart() {
    let mut bench = Bench::new();
    let envelope = restart("c1");
    assert!(accepted(&bench.handle(&envelope)));
    let why = bench.refusal(&envelope, "c1", &idle());
    assert_eq!(why, "this command has already been received");

    // Whether or not its outcome was written before the agent stopped.
    bench.restart();
    bench.refusal(&envelope, "c1", &idle());
    bench.executor.finish("c1", Ok(None));
    bench.restart();
    let why = bench.refusal(&envelope, "c1", &idle());
    assert_eq!(why, "this command has already been received");
    assert!(accepted(&bench.handle(&restart("c2"))));
}

#[test]
fn an_unsynchronised_clock_refuses_everything_and_uses_up_nothing() {
    let mut bench = Bench::new();
    bench.power.set_clock_synced(false);
    let why = bench.refusal(&restart("c1"), "c1", &idle());
    assert_eq!(why, "the clock of the node is not synchronised yet");
    // Not called expired by a clock that is wrong.
    let mut old = command("c2", Action::CollectDiagnostics);
    old.issued_at = UnixMs(NOW.0 - 400_000);
    old.expires_at = UnixMs(NOW.0 - 200_000);
    let why = bench.refusal(&signed(&old), "c2", &idle());
    assert_eq!(why, "the clock of the node is not synchronised yet");
    assert!(bench.lines().is_empty());

    bench.power.set_clock_synced(true);
    assert!(accepted(&bench.handle(&restart("c1"))));
}

#[test]
fn without_force_a_shutdown_is_refused_while_requests_may_be_running() {
    let mut bench = Bench::new();
    let busy = Situation {
        in_flight: Some(2),
        ..idle()
    };
    let unknown = Situation {
        in_flight: None,
        ..idle()
    };
    let why = bench.refusal(&shutdown("c1", false), "c1", &busy);
    assert_eq!(why, "2 requests in flight");
    let why = bench.refusal(&shutdown("c2", false), "c2", &unknown);
    assert_eq!(
        why,
        "llama-swap does not answer: the requests in flight are unknown"
    );
    for (id, situation) in [("c3", &busy), ("c4", &unknown)] {
        let decision = bench.executor.handle(&shutdown(id, true), situation);
        assert!(accepted(&decision), "{decision:?}");
    }
    // Requests in flight do not stop the other commands.
    let decision = bench.executor.handle(&restart("c5"), &busy);
    assert!(accepted(&decision));
}

#[test]
fn a_refused_command_does_not_run_later() {
    let mut bench = Bench::new();
    let busy = Situation {
        in_flight: Some(1),
        ..idle()
    };
    let envelope = shutdown("c1", false);
    bench.refusal(&envelope, "c1", &busy);
    let lines = bench.lines();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["outcome"], "rejected");
    // Sent again by the gateway when the node is idle.
    bench.restart();
    let why = bench.refusal(&envelope, "c1", &idle());
    assert_eq!(why, "this command has already been received");
}

#[test]
fn wake_on_lan_off_refuses_every_shutdown() {
    let mut bench = Bench::new();
    let disabled = Situation {
        wake_on_lan: Some(false),
        ..idle()
    };
    for (id, force) in [("c1", false), ("c2", true)] {
        let why = bench.refusal(&shutdown(id, force), id, &disabled);
        assert_eq!(
            why,
            "Wake-on-LAN is disabled: nobody could switch the node on again"
        );
    }
    let unknown = Situation {
        wake_on_lan: None,
        ..idle()
    };
    let decision = bench.executor.handle(&shutdown("c3", false), &unknown);
    assert!(accepted(&decision));
}

#[test]
fn a_node_going_off_takes_no_other_work() {
    let mut bench = Bench::new();
    let leaving = Situation {
        shutting_down: true,
        ..idle()
    };
    for (id, envelope) in [("c1", shutdown("c1", true)), ("c2", restart("c2"))] {
        let why = bench.refusal(&envelope, id, &leaving);
        assert_eq!(why, "the node is already being powered off");
    }
    let diagnostics = signed(&command("c3", Action::CollectDiagnostics));
    let decision = bench.executor.handle(&diagnostics, &leaving);
    assert!(accepted(&decision));
}

// The journal.

#[test]
fn a_journal_that_cannot_be_written_refuses() {
    let mut bench = Bench::new();
    // A directory where the file should be: neither readable nor writable.
    fs::create_dir(bench.journal()).unwrap();
    let why = bench.refusal(&restart("c1"), "c1", &idle());
    assert_eq!(why, "the journal of the commands cannot be used");
    // It is tried again: no restart is needed once it is repaired.
    fs::remove_dir(bench.journal()).unwrap();
    assert!(accepted(&bench.handle(&restart("c1"))));

    // Readable, but there is no room (or no permission) for one more line.
    let mut bench = Bench::new();
    assert!(accepted(&bench.handle(&restart("c1"))));
    fs::remove_file(bench.journal()).unwrap();
    std::os::unix::fs::symlink("/dev/full", bench.journal()).unwrap();
    let why = bench.refusal(&restart("c2"), "c2", &idle());
    assert_eq!(why, "the journal of the commands cannot be used");
}

#[test]
fn a_last_line_cut_by_a_power_loss_is_tolerated() {
    // Cut in the middle, zeros left by the file system, or whole but for the
    // end of the line.
    let whole = |id: &str| {
        format!(
            "{{\"id\":\"{id}\",\"action\":\"shutdown\",\"outcome\":\"started\",\"at\":1,\"expires_at\":2}}"
        )
    };
    for (tail, known) in [
        (whole("c2")[..20].to_owned(), false),
        ("\0\0\0\0".to_owned(), false),
        (whole("c2"), true),
    ] {
        let mut bench = Bench::new();
        fs::write(bench.journal(), format!("{}\n{tail}", whole("c1"))).unwrap();
        bench.refusal(&restart("c1"), "c1", &idle());
        assert_eq!(accepted(&bench.handle(&restart("c2"))), !known, "{tail:?}");
        // What is added next does not end up on the broken line.
        assert!(accepted(&bench.handle(&restart("c3"))));
        bench.restart();
        for id in ["c1", "c2", "c3"] {
            let why = bench.refusal(&restart(id), id, &idle());
            assert_eq!(why, "this command has already been received");
        }
        assert!(bench.lines().len() >= 3);
    }
}

#[test]
fn a_journal_broken_in_the_middle_refuses() {
    let mut bench = Bench::new();
    assert!(accepted(&bench.handle(&restart("c1"))));
    let good = fs::read_to_string(bench.journal()).unwrap();
    fs::write(bench.journal(), format!("garbage\n{good}")).unwrap();
    bench.restart();
    let why = bench.refusal(&restart("c2"), "c2", &idle());
    assert_eq!(why, "the journal of the commands cannot be used");
    // And it is left as it was, for somebody to look at.
    assert!(
        fs::read_to_string(bench.journal())
            .unwrap()
            .starts_with("garbage")
    );
}

#[test]
fn the_journal_forgets_only_what_expired_long_ago() {
    let mut bench = Bench::new();
    let old = NOW.0 - 2 * 24 * 3600 * 1000;
    let recent = NOW.0 - 3600 * 1000;
    let mut text = String::new();
    for index in 0..3000 {
        let expires_at = if index % 2 == 0 { old } else { recent };
        text.push_str(&format!(
            "{{\"id\":\"p{index}\",\"action\":\"shutdown\",\"outcome\":\"succeeded\",\"at\":1,\"expires_at\":{expires_at}}}\n"
        ));
    }
    fs::write(bench.journal(), text).unwrap();
    assert!(accepted(&bench.handle(&restart("c1"))));
    let ids: Vec<String> = bench
        .lines()
        .iter()
        .map(|line| line["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids.len(), 1501, "the old half is gone");
    assert!(ids.contains(&"p1".to_owned()) && ids.contains(&"c1".to_owned()));
    assert!(!ids.contains(&"p0".to_owned()));
    bench.restart();
    bench.refusal(&restart("p1"), "p1", &idle());
    bench.refusal(&restart("c1"), "c1", &idle());
}

#[test]
fn the_journal_is_for_root_only() {
    use std::os::unix::fs::PermissionsExt;
    let mut bench = Bench::new();
    bench.handle(&restart("c1"));
    let mode = fs::metadata(bench.journal()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn a_journal_whose_name_may_not_be_on_the_disk_refuses() {
    use std::os::unix::fs::PermissionsExt;
    let mut bench = Bench::new();
    let old = NOW.0 - 2 * 24 * 3600 * 1000;
    let line = |index: i32| {
        // One stays when the others are forgotten.
        let expires_at = if index == 0 { NOW.0 } else { old };
        format!(
            "{{\"id\":\"p{index}\",\"action\":\"shutdown\",\"outcome\":\"succeeded\",\"at\":1,\"expires_at\":{expires_at}}}\n"
        )
    };
    fs::write(bench.journal(), (0..1001).map(line).collect::<String>()).unwrap();
    // Files can be written and renamed in it, but not the directory synced:
    // that needs to open it.
    let mode = |mode| fs::set_permissions(bench.dir.path(), fs::Permissions::from_mode(mode));
    mode(0o300).unwrap();
    let first = bench.executor.handle(&restart("c1"), &idle());
    let second = bench.executor.handle(&restart("c2"), &idle());
    mode(0o700).unwrap();
    assert!(!accepted(&first), "{first:?}");
    assert!(!accepted(&second), "{second:?}");
    // It is tried again, and no id was used up.
    assert!(accepted(&bench.handle(&restart("c1"))));
    assert!(accepted(&bench.handle(&restart("c2"))));
}

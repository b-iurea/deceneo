//! What the agent does to the machine: power it off, restart a service, ask
//! whether the clock is right.
//!
//! [`Power`] is what the rest of the agent sees, so that a test never touches
//! the machine it runs on. [`SystemdPower`] is the real one. It starts
//! programs directly, never through a shell, with arguments that are fixed but
//! for the unit and the user of the settings, which are checked there. Every
//! program has a time limit, after which it is killed.
//!
//! The calls block for as long as the program runs: call them from a blocking
//! task.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use deceneo_proto::Service;

use crate::settings::SystemdUnit;

pub trait Power: Send + Sync {
    /// Asks for the power-off; `Ok` means that the machine has begun.
    fn power_off(&self) -> io::Result<()>;
    fn restart_service(&self, service: Service) -> io::Result<()>;
    /// Whether the wall clock has been set by a time server. `false` when it
    /// cannot be told.
    fn clock_synced(&self) -> bool;
}

/// Asking takes no time; a shutdown that waits for something is not refused.
const POWER_OFF_LIMIT: Duration = Duration::from_secs(20);
/// Longer than the 90 s systemd gives a service to stop.
const RESTART_LIMIT: Duration = Duration::from_secs(120);
const CLOCK_LIMIT: Duration = Duration::from_secs(5);

/// How much of what a program writes is read.
const MAX_OUTPUT: u64 = 4096;

/// Through `systemctl` and `timedatectl`.
#[derive(Debug, Clone)]
pub struct SystemdPower {
    llama_swap: SystemdUnit,
    systemctl: PathBuf,
    timedatectl: PathBuf,
}

impl SystemdPower {
    pub fn new(llama_swap: SystemdUnit) -> Self {
        Self {
            llama_swap,
            systemctl: PathBuf::from("/usr/bin/systemctl"),
            timedatectl: PathBuf::from("/usr/bin/timedatectl"),
        }
    }

    fn restart_arguments(&self, service: Service) -> Vec<String> {
        let unit = match service {
            Service::LlamaSwap => &self.llama_swap,
        };
        let mut arguments = Vec::new();
        if let Some(user) = &unit.user {
            arguments.push("--user".to_owned());
            // `user@` is that user on this machine.
            arguments.push(format!("--machine={user}@"));
        }
        arguments.extend(["--no-ask-password", "restart", "--"].map(str::to_owned));
        arguments.push(unit.name.clone());
        arguments
    }
}

impl Power for SystemdPower {
    /// An error if something holds a lock that blocks shutdowns: the agent
    /// tries again after another idle period. A lock that only delays them
    /// (`unattended-upgrades` has one) is waited for by systemd, after this
    /// returns.
    ///
    /// It is logind that refuses, to root as well since systemd 257; on an
    /// older one root ignores the locks. Not `--check-inhibitors=yes`: with it
    /// systemctl also refuses while another user is logged in, and a session
    /// of ssh left open would keep the node on for ever.
    fn power_off(&self) -> io::Result<()> {
        let arguments = ["--no-ask-password", "--no-wall", "poweroff"].map(str::to_owned);
        run(&self.systemctl, &arguments, POWER_OFF_LIMIT).map(|_| ())
    }

    fn restart_service(&self, service: Service) -> io::Result<()> {
        let arguments = self.restart_arguments(service);
        run(&self.systemctl, &arguments, RESTART_LIMIT).map(|_| ())
    }

    fn clock_synced(&self) -> bool {
        let arguments = ["show", "--property=NTPSynchronized", "--value"].map(str::to_owned);
        match run(&self.timedatectl, &arguments, CLOCK_LIMIT) {
            Ok(output) => output.trim() == "yes",
            Err(error) => {
                tracing::warn!(%error, "cannot tell whether the clock is synchronised");
                false
            }
        }
    }
}

/// How often a running program is looked at.
const POLL: Duration = Duration::from_millis(10);
/// How long the output of a program that has ended may take to be read.
const OUTPUT_LIMIT: Duration = Duration::from_millis(500);

/// Runs `program` to its end, or kills it after `limit`. `Ok` is what it wrote
/// on its standard output; an error holds what it wrote on the other one.
fn run(program: &Path, arguments: &[String], limit: Duration) -> io::Result<String> {
    let mut child = Command::new(program)
        .args(arguments)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let output = child.stdout.take().map(read);
    let errors = child.stderr.take().map(read);
    let status = wait(&mut child, limit)?;
    if status.success() {
        return Ok(text(output));
    }
    let errors = text(errors);
    let first = errors.lines().next().unwrap_or_default();
    Err(io::Error::other(format!("{status}: {first}")))
}

fn wait(child: &mut Child, limit: Duration) -> io::Result<ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            // It may have ended in this instant: then there is nothing to kill.
            let _ = child.kill();
            child.wait()?;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("no answer in {} s", limit.as_secs()),
            ));
        }
        std::thread::sleep(POLL);
    }
}

/// Reads the beginning of `stream` in a thread of its own and throws the rest
/// away, so that a program that writes a lot is not blocked.
fn read(mut stream: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut beginning = Vec::new();
        let _ = (&mut stream).take(MAX_OUTPUT).read_to_end(&mut beginning);
        // Nobody waits for the output of a program that was killed.
        let _ = sender.send(beginning);
        let _ = io::copy(&mut stream, &mut io::sink());
    });
    receiver
}

/// Bounded: a process the program left behind can keep its output open.
fn text(output: Option<mpsc::Receiver<Vec<u8>>>) -> String {
    let bytes = output
        .and_then(|output| output.recv_timeout(OUTPUT_LIMIT).ok())
        .unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    /// A program that behaves as `script` says, removed at the end.
    struct Fake(PathBuf);

    impl Fake {
        fn new(script: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "deceneo-fake-program-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&path, PermissionsExt::from_mode(0o700)).unwrap();
            Self(path)
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn unit(user: Option<&str>) -> SystemdUnit {
        SystemdUnit {
            name: "llama-swap.service".to_owned(),
            user: user.map(str::to_owned),
        }
    }

    /// Both programs replaced by `script`.
    fn power(script: &Fake) -> SystemdPower {
        SystemdPower {
            llama_swap: unit(None),
            systemctl: script.0.clone(),
            timedatectl: script.0.clone(),
        }
    }

    /// A program just written may still be open for writing in a process that
    /// another test is starting.
    fn try_run(program: &Path, arguments: &[String], limit: Duration) -> io::Result<String> {
        loop {
            match run(program, arguments, limit) {
                Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy => {}
                other => return other,
            }
        }
    }

    #[test]
    fn a_user_unit_is_restarted_in_its_users_manager() {
        assert_eq!(
            SystemdPower::new(unit(Some("ai"))).restart_arguments(Service::LlamaSwap),
            [
                "--user",
                "--machine=ai@",
                "--no-ask-password",
                "restart",
                "--",
                "llama-swap.service"
            ]
        );
        assert_eq!(
            SystemdPower::new(unit(None)).restart_arguments(Service::LlamaSwap),
            ["--no-ask-password", "restart", "--", "llama-swap.service"]
        );
    }

    #[test]
    fn the_power_off_asks_nobody_and_does_not_look_at_who_is_logged_in() {
        let echo = Fake::new(r#"echo "$@" >&2; exit 1"#);
        let _ = try_run(&echo.0, &[], CLOCK_LIMIT);
        let said = power(&echo).power_off().unwrap_err().to_string();
        // No `--check-inhibitors=yes`: with it a session of ssh left open would
        // keep the node on for ever. logind looks at the locks by itself.
        let expected = ": --no-ask-password --no-wall poweroff";
        assert!(said.ends_with(expected), "{said}");
    }

    #[test]
    fn arguments_reach_the_program_as_they_are() {
        let echo = Fake::new(r#"for a in "$@"; do echo "[$a]"; done"#);
        let arguments = ["a b", "$(id)", ";", "*"].map(str::to_owned);
        let output = try_run(&echo.0, &arguments, CLOCK_LIMIT).unwrap();
        assert_eq!(output, "[a b]\n[$(id)]\n[;]\n[*]\n");
    }

    #[test]
    fn a_failure_says_what_the_program_said() {
        let failing = Fake::new("echo 'Unit not found.' >&2; exit 5");
        let error = try_run(&failing.0, &[], CLOCK_LIMIT).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("Unit not found."), "{text}");
        assert!(text.contains('5'), "{text}");
    }

    #[test]
    fn a_program_that_hangs_is_killed() {
        // It leaves a child behind that keeps the output open.
        let hanging = Fake::new("sleep 30 & sleep 30");
        let started = Instant::now();
        let error = try_run(&hanging.0, &[], Duration::from_millis(100)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_program_that_writes_a_lot_does_not_get_stuck() {
        let chatty = Fake::new("head -c 1000000 /dev/zero | tr '\\0' x; echo end >&2");
        let output = try_run(&chatty.0, &[], CLOCK_LIMIT).unwrap();
        assert!(output.len() as u64 <= MAX_OUTPUT);
    }

    #[test]
    fn the_clock_is_right_only_if_the_answer_is_yes() {
        for (script, synced) in [
            ("echo yes", true),
            ("echo no", false),
            ("echo", false),
            ("echo yes; exit 1", false),
        ] {
            let fake = Fake::new(script);
            // Written and closed: wait until it can be started.
            let _ = try_run(&fake.0, &[], CLOCK_LIMIT);
            assert_eq!(power(&fake).clock_synced(), synced, "{script}");
        }
        let mut missing = power(&Fake::new(""));
        missing.timedatectl = PathBuf::from("/nonexistent/timedatectl");
        assert!(!missing.clock_synced());
    }
}

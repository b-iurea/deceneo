//! The options, and the two ways of running they allow.
//!
//! - **Loopback.** The page is for this machine alone, without a password. This
//!   is what comes without other options.
//! - **Network.** Other machines reach it, and then it wants everything:
//!   certificate, key, password and the names it answers to. One of them chooses
//!   this way, whatever the address, and nothing starts until all are there.

use std::ffi::OsString;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, Subcommand};

/// Shows what the Deceneo gateway and its nodes are doing, on one page for a
/// browser. It changes nothing.
#[derive(Debug, Parser)]
#[command(
    version,
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
struct Options {
    /// Where the page is served. An address that other machines can reach needs
    /// all of --certificate, --key, --password-file and --name. Without them it
    /// is for this machine only: from another one go through an SSH tunnel.
    #[arg(long, default_value = "127.0.0.1:7090", value_parser = address)]
    listen: SocketAddr,
    /// The control API of the gateway. On this machine only, because the token
    /// travels in clear.
    #[arg(long, default_value = "127.0.0.1:7080", value_parser = gateway_address)]
    gateway: SocketAddr,
    /// The file that holds the token of the control API.
    #[arg(long, required = true)]
    token_file: Option<PathBuf>,
    /// The certificate shown to the browsers, in PEM, with its chain if it has
    /// one.
    #[arg(long)]
    certificate: Option<PathBuf>,
    /// The private key of the certificate, in PEM.
    #[arg(long)]
    key: Option<PathBuf>,
    /// The file made by `set-password`.
    #[arg(long)]
    password_file: Option<PathBuf>,
    /// The address or the name typed in the browser, without `https://` and
    /// without the port. Give it again for another one.
    #[arg(long = "name", value_parser = name)]
    names: Vec<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Asks for the password of the page, at a terminal, and writes only a hash
    /// of it. Restart the service afterwards: everybody has to sign in again.
    SetPassword {
        /// Where the hash goes. If there is one already it is replaced.
        file: PathBuf,
        /// Do not ask: the password is the only line of the standard input. For
        /// a script that installs.
        #[arg(long)]
        stdin: bool,
    },
}

/// What to do.
#[derive(Debug, Clone)]
pub enum Task {
    Serve(Arguments),
    SetPassword { file: PathBuf, stdin: bool },
}

/// How to serve the page.
#[derive(Debug, Clone)]
pub struct Arguments {
    pub listen: SocketAddr,
    pub gateway: SocketAddr,
    pub token_file: PathBuf,
    /// Without it only this machine may reach `listen`.
    pub network: Option<Network>,
}

/// What it takes to be reached from other machines.
#[derive(Debug, Clone)]
pub struct Network {
    pub certificate: PathBuf,
    pub key: PathBuf,
    pub password_file: PathBuf,
    /// As a browser writes them in `Host`, without the port. Never empty.
    pub names: Vec<String>,
}

impl Task {
    /// What the command line says. If it is wrong the program ends here.
    pub fn parse() -> Self {
        Self::try_parse_from(std::env::args_os()).unwrap_or_else(|error| error.exit())
    }

    pub fn try_parse_from<I, T>(words: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let options = Options::try_parse_from(words)?;
        if let Some(Command::SetPassword { file, stdin }) = options.command {
            return Ok(Self::SetPassword { file, stdin });
        }
        options
            .arguments()
            .map(Self::Serve)
            .map_err(|reason| Options::command().error(ErrorKind::MissingRequiredArgument, reason))
    }
}

impl Options {
    fn arguments(self) -> Result<Arguments, String> {
        let missing: Vec<&str> = [
            ("--certificate", self.certificate.is_none()),
            ("--key", self.key.is_none()),
            ("--password-file", self.password_file.is_none()),
            ("--name", self.names.is_empty()),
        ]
        .into_iter()
        .filter_map(|(option, is_missing)| is_missing.then_some(option))
        .collect();
        let network = match (self.certificate, self.key, self.password_file) {
            (Some(certificate), Some(key), Some(password_file)) if missing.is_empty() => {
                Some(Network {
                    certificate,
                    key,
                    password_file,
                    names: self.names,
                })
            }
            // None of the four.
            _ if missing.len() == 4 && self.listen.ip().is_loopback() => None,
            _ => {
                return Err(format!(
                    "{} is served with https and a password only if all of --certificate, --key, \
                     --password-file and --name are there. Missing: {}\n\n\
                     For a page without a sign-in, that only this machine can reach, give none of \
                     them and an address like 127.0.0.1:7090.",
                    self.listen,
                    missing.join(", ")
                ));
            }
        };
        Ok(Arguments {
            listen: self.listen,
            gateway: self.gateway,
            // clap has already asked for it.
            token_file: self.token_file.ok_or("--token-file is missing")?,
            network,
        })
    }
}

fn address(text: &str) -> Result<SocketAddr, String> {
    text.parse()
        .map_err(|_| "must be an address and a port, like 127.0.0.1:7090".to_owned())
}

fn gateway_address(text: &str) -> Result<SocketAddr, String> {
    let address = address(text)?;
    if address.ip().is_loopback() {
        Ok(address)
    } else {
        Err(
            "the token travels in clear. It must be an address of this machine alone, like \
             127.0.0.1:7080"
                .to_owned(),
        )
    }
}

/// The name as a browser writes it in `Host`.
fn name(text: &str) -> Result<String, String> {
    if let Ok(address) = text.parse::<Ipv4Addr>() {
        return Ok(address.to_string());
    }
    let inside = text
        .strip_prefix('[')
        .and_then(|text| text.strip_suffix(']'));
    if let Ok(address) = inside.unwrap_or(text).parse::<Ipv6Addr>() {
        return Ok(format!("[{address}]"));
    }
    let is_label = |label: &str| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    // A browser takes a name that ends with a number for an address.
    let last = text.rsplit('.').next().unwrap_or_default();
    let is_address = last.bytes().all(|byte| byte.is_ascii_digit());
    if text.split('.').all(is_label) && !is_address {
        Ok(text.to_ascii_lowercase())
    } else {
        Err(
            "must be an address or a name as it is typed in the browser, like 192.0.2.10 or \
             dashboard.example, without https:// and without the port"
                .to_owned(),
        )
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const ALL: [&str; 8] = [
        "--certificate",
        "page.crt",
        "--key",
        "page.key",
        "--password-file",
        "password",
        "--name",
        "192.0.2.10",
    ];

    fn parse(options: &[&str]) -> Result<Arguments, String> {
        let always = ["deceneo-dashboard", "--token-file", "token"];
        match Task::try_parse_from(always.iter().chain(options)) {
            Ok(Task::Serve(arguments)) => Ok(arguments),
            Ok(other) => panic!("{other:?}"),
            Err(error) => Err(error.to_string()),
        }
    }

    #[test]
    fn the_defaults_are_those_of_the_documents() {
        let arguments = parse(&[]).unwrap();
        assert_eq!(arguments.listen.to_string(), "127.0.0.1:7090");
        assert_eq!(arguments.gateway.to_string(), "127.0.0.1:7080");
        assert!(arguments.network.is_none());
        let nothing = Task::try_parse_from(["deceneo-dashboard"]).unwrap_err();
        assert!(nothing.to_string().contains("--token-file"), "{nothing}");
    }

    #[test]
    fn without_the_rest_only_this_machine_is_served() {
        for option in ["--listen", "--gateway"] {
            for address in ["127.0.0.1:1", "127.8.9.1:80", "[::1]:7080"] {
                assert!(parse(&[option, address]).is_ok(), "{option} {address}");
            }
            for address in [
                "0.0.0.0:7090",
                "[::]:7090",
                "192.0.2.10:7090",
                "[::ffff:192.0.2.10]:7090",
                "gateway.example:7090",
                "127.0.0.1",
                "",
            ] {
                assert!(parse(&[option, address]).is_err(), "{option} {address}");
            }
        }
        let refused = parse(&["--listen", "0.0.0.0:7090"]).unwrap_err();
        for said in ["--certificate", "--key", "--password-file", "--name"] {
            assert!(refused.contains(said), "{refused}");
        }
    }

    /// Whatever else is there, and on loopback too: no half way.
    #[test]
    fn the_network_wants_everything() {
        for listen in [
            "0.0.0.0:8443",
            "192.0.2.10:8443",
            "[::]:8443",
            "127.0.0.1:0",
        ] {
            let mut options = vec!["--listen", listen];
            options.extend(ALL);
            let network = parse(&options).unwrap().network.unwrap();
            assert_eq!(network.names, ["192.0.2.10"]);
            assert_eq!(network.key, PathBuf::from("page.key"));

            for given in 1..15 {
                // Each pair of ALL is an option and its value.
                let is_given = |index: usize| given & (1 << index) != 0;
                let mut options = vec!["--listen", listen];
                for (index, pair) in ALL.chunks(2).enumerate() {
                    if is_given(index) {
                        options.extend(pair);
                    }
                }
                let refused = parse(&options).unwrap_err();
                let (_, missing) = refused.split_once("Missing: ").unwrap();
                let missing = missing.lines().next().unwrap();
                for (index, pair) in ALL.chunks(2).enumerate() {
                    let said = missing.contains(pair[0]);
                    assert_eq!(said, !is_given(index), "{options:?}: {refused}");
                }
            }
        }
    }

    /// The way to the gateway stays on this machine.
    #[test]
    fn the_gateway_is_never_far() {
        let mut options = vec!["--gateway", "192.0.2.10:7080"];
        options.extend(ALL);
        let refused = parse(&options).unwrap_err();
        assert!(refused.contains("in clear"), "{refused}");
    }

    #[test]
    fn a_name_is_what_a_browser_would_write() {
        for (typed, meant) in [
            ("192.0.2.10", "192.0.2.10"),
            ("Dashboard.Example", "dashboard.example"),
            ("vm", "vm"),
            ("vm-1.lan", "vm-1.lan"),
            ("2001:DB8:0:0::10", "[2001:db8::10]"),
            ("[::1]", "[::1]"),
        ] {
            assert_eq!(name(typed).as_deref(), Ok(meant), "{typed}");
        }
        for typed in [
            "",
            "https://192.0.2.10",
            "192.0.2.10:8443",
            "[::1]:8443",
            "[192.0.2.10]",
            "192.0.2.256",
            "192.0.2",
            "vm.lan.",
            ".lan",
            "a..b",
            "*.lan",
            "two words",
            "vm/",
            "user@vm",
            "-vm",
        ] {
            assert!(name(typed).is_err(), "{typed}");
        }
    }

    #[test]
    fn setting_the_password_needs_nothing_but_the_file() {
        let task = Task::try_parse_from(["deceneo-dashboard", "set-password", "file"]);
        assert!(
            matches!(task, Ok(Task::SetPassword { file, stdin: false }) if file.as_os_str() == "file")
        );
        // Never as an argument: every user of the machine would see it.
        for words in [
            &["deceneo-dashboard", "set-password"][..],
            &["deceneo-dashboard", "set-password", "file", "my password"],
        ] {
            assert!(Task::try_parse_from(words).is_err(), "{words:?}");
        }
    }
}

#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The example settings in `deploy/` are read by the code of the programs, so
//! that an example nobody could start with does not stay there.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use deceneo_proto::GatewayConfig;

fn deploy() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy")
}

fn gateway_settings(path: &Path) -> deceneo_gateway::settings::Settings {
    deceneo_gateway::settings::Settings::load(path).unwrap()
}

fn gateway_config(path: &Path) -> GatewayConfig {
    deceneo_gateway::config::load(path).unwrap()
}

fn agent_settings(path: &Path) -> deceneo_agent::settings::Settings {
    deceneo_agent::settings::Settings::load(path).unwrap()
}

/// Every TOML file below `directory`, as a path from there.
fn toml_files(directory: &Path) -> BTreeSet<PathBuf> {
    let mut found = BTreeSet::new();
    let mut open = vec![directory.to_owned()];
    while let Some(next) = open.pop() {
        for entry in std::fs::read_dir(next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                open.push(path);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "toml")
            {
                found.insert(path.strip_prefix(directory).unwrap().to_owned());
            }
        }
    }
    found
}

/// Whoever adds an example adds it here, with the code that reads it.
#[test]
fn the_programs_accept_every_example() {
    let deploy = deploy();
    let mut read = BTreeSet::new();
    let mut example = |name: &str| {
        read.insert(PathBuf::from(name));
        deploy.join(name)
    };
    let machine = gateway_settings(&example("vm/gateway.toml"));
    let served = gateway_config(&example("vm/config.toml"));
    let agent = agent_settings(&example("node/agent.toml"));
    // The one a first installation begins with, which has no nodes yet.
    assert!(
        gateway_config(&example("setup/config.toml"))
            .nodes
            .is_empty()
    );
    assert_eq!(toml_files(&deploy), read, "an example is not covered");

    // They belong together: what one says of the other holds.
    let node = &served.nodes[0];
    assert_eq!(node.id, agent.node_id);
    let with_key: Vec<_> = machine.nodes.api_key_files.keys().collect();
    assert_eq!(with_key, [&node.id]);
    let agents = format!(":{}", machine.agents.listen.port());
    assert!(
        agent.gateway_url.ends_with(&agents),
        "{}",
        agent.gateway_url
    );
    let port = |url: &str| url.rsplit(':').next().unwrap().to_owned();
    assert_eq!(port(&node.llama_swap_url), port(&agent.llama_swap_url));
    // An agent that has been trying for a while is back before the gateway gives
    // it up and wakes another node.
    let (grace, longest) = (
        machine.timings.reconnect_grace_ms,
        agent.timings.backoff_max_ms,
    );
    assert!(grace >= longest + 5_000, "{grace} ms, {longest} ms");
}

/// A line like `# listen = "0.0.0.0:443"` tells a default: it must be the real
/// one, or whoever reads it believes something false.
#[test]
fn the_defaults_in_the_comments_are_the_real_ones() {
    let deploy = deploy();
    let uncommented = |name: &str| {
        let text = std::fs::read_to_string(deploy.join(name)).unwrap();
        let is_setting = |line: &str| {
            let is_name = |name: &str| {
                let allowed = |ch: char| ch.is_ascii_lowercase() || "0123456789_.".contains(ch);
                !name.is_empty() && name.chars().all(allowed)
            };
            let table = line
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'));
            let setting = line.split_once(" = ").map(|(name, _)| name);
            table.or(setting).is_some_and(is_name)
        };
        let lines = text.lines().map(|line| {
            let setting = line.strip_prefix("# ").filter(|line| is_setting(line));
            setting.unwrap_or(line)
        });
        let text = lines.collect::<Vec<_>>().join("\n");
        let changed = std::env::temp_dir().join(format!(
            "deceneo-deploy-{}-{}",
            std::process::id(),
            name.replace('/', "-")
        ));
        std::fs::write(&changed, &text).unwrap();
        (changed, text)
    };

    let (path, text) = uncommented("vm/gateway.toml");
    assert_eq!(
        gateway_settings(&path),
        gateway_settings(&deploy.join("vm/gateway.toml"))
    );
    // Every limit and every wait is there.
    let written: toml::Table = text.parse().unwrap();
    let count = |table: &str| written[table].as_table().unwrap().len();
    assert_eq!((count("limits"), count("timings")), (7, 7));
    std::fs::remove_file(path).unwrap();

    let (path, _) = uncommented("vm/config.toml");
    let policy = gateway_config(&path).policy;
    assert_eq!(policy, deceneo_proto::Policy::default());
    std::fs::remove_file(path).unwrap();

    let (path, text) = uncommented("node/agent.toml");
    let (all, example) = (
        agent_settings(&path),
        agent_settings(&deploy.join("node/agent.toml")),
    );
    assert_eq!(all.timings, example.timings);
    let written: toml::Table = text.parse().unwrap();
    assert_eq!(written["timings"].as_table().unwrap().len(), 15);
    std::fs::remove_file(path).unwrap();
}

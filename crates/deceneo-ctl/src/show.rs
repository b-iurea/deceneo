//! What is printed: tables for people, JSON for programs.

use std::io::Write;

use anyhow::Context;
use deceneo_proto::UnixMs;
use serde_json::Value;

use crate::when;

pub fn json(out: &mut dyn Write, value: &Value) -> anyhow::Result<()> {
    writeln!(out, "{value:#}").context("cannot print")
}

pub fn line(out: &mut dyn Write, text: &str) -> anyhow::Result<()> {
    writeln!(out, "{text}").context("cannot print")
}

/// Nothing that arrives may move the cursor or change the terminal: part of it
/// was written by the clients and by the nodes.
pub fn clean(text: &str) -> String {
    let harmless = |ch: char| if ch.is_control() { '\u{fffd}' } else { ch };
    text.chars().map(harmless).collect()
}

pub fn nodes(out: &mut dyn Write, answer: &Value) -> anyhow::Result<()> {
    let rows = rows(answer, "nodes", |node| {
        let ready = field(node, "ready") == "true";
        let maintenance = field(node, "maintenance") == "true";
        vec![
            field(node, "id"),
            field(node, "phase"),
            if ready { "yes" } else { "no" }.to_owned(),
            field(node, "loaded"),
            [maintenance.then(|| "maintenance".to_owned()), trouble(node)]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("; "),
        ]
    });
    table(out, &["NODE", "STATE", "READY", "MODEL", ""], &rows)?;
    let count = |name| field(answer, name);
    let text = format!(
        "\n{} calls waiting, {} running",
        count("waiting_calls"),
        count("running_calls")
    );
    line(out, &text)
}

/// What is wrong with a node and, if it is for the operator, what to do.
fn trouble(node: &Value) -> Option<String> {
    let times = number(node, "never_ready").unwrap_or(0);
    let mut text = if times == 0 {
        // Why it is in error, if it is.
        clean(node.get("cause")?.as_str()?)
    } else {
        let plural = if times == 1 { "" } else { "s" };
        format!("never ready {times} time{plural} in a row")
    };
    if let Some(until) = number(node, "held_off_until") {
        let until = when::text(UnixMs(until));
        text += &format!(": calls do not wake it before {until}, `deceneo-ctl wake` does");
    } else if field(node, "calls_may_wake") == "false" && field(node, "phase") == "error" {
        text += ": calls do not wake it any more, `deceneo-ctl wake` does";
    }
    Some(text)
}

pub fn calls(out: &mut dyn Write, answer: &Value) -> anyhow::Result<()> {
    let rows = rows(answer, "calls", |call| {
        let received = number(call, "received_at");
        let after = |name: &str| match (received, number(call, name)) {
            (Some(from), Some(to)) => format!("{}s", tenths(to.saturating_sub(from))),
            _ => "-".to_owned(),
        };
        vec![
            received.map_or_else(|| "-".to_owned(), |at| when::text(UnixMs(at))),
            field(call, "client"),
            field(call, "class"),
            field(call, "model"),
            field(call, "node"),
            after("first_byte_at"),
            after("finished_at"),
            field(call, "tokens_in"),
            field(call, "tokens_out"),
            field(call, "outcome"),
        ]
    });
    let header = [
        "RECEIVED", "CLIENT", "CLASS", "MODEL", "NODE", "FIRST", "TOTAL", "IN", "OUT", "OUTCOME",
    ];
    table(out, &header, &rows)
}

fn rows(answer: &Value, list: &str, row: impl Fn(&Value) -> Vec<String>) -> Vec<Vec<String>> {
    let entries = answer.get(list).and_then(Value::as_array);
    entries.into_iter().flatten().map(row).collect()
}

/// What is not known is a dash, never a zero.
fn field(entry: &Value, name: &str) -> String {
    match entry.get(name) {
        None | Some(Value::Null) => "-".to_owned(),
        Some(Value::String(text)) => clean(text),
        Some(other) => clean(&other.to_string()),
    }
}

fn number(entry: &Value, name: &str) -> Option<i64> {
    entry.get(name).and_then(Value::as_i64)
}

/// Milliseconds as seconds with one decimal.
fn tenths(ms: i64) -> String {
    format!("{}.{}", ms / 1000, (ms % 1000).abs() / 100)
}

fn table(out: &mut dyn Write, header: &[&str], rows: &[Vec<String>]) -> anyhow::Result<()> {
    let header: Vec<String> = header.iter().map(|name| (*name).to_owned()).collect();
    let width = |column: usize| {
        let cells = rows
            .iter()
            .chain([&header])
            .filter_map(|row| row.get(column));
        cells.map(|cell| cell.chars().count()).max().unwrap_or(0)
    };
    let widths: Vec<usize> = (0..header.len()).map(width).collect();
    for row in [&header].into_iter().chain(rows) {
        let cells = row.iter().zip(&widths);
        let text: Vec<String> = cells
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        line(out, text.join("  ").trim_end())?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;

    fn printed(print: impl Fn(&mut dyn Write) -> anyhow::Result<()>) -> String {
        let mut out = Vec::new();
        print(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn nodes_are_a_table() {
        let answer = json!({"waiting_calls": 2, "running_calls": 0, "nodes": [
            {"id": "node-a", "phase": "online", "ready": true, "loaded": "qwen4-35b",
             "maintenance": false},
            {"id": "b", "phase": "shutting_down", "ready": false, "loaded": null,
             "maintenance": true},
        ]});
        let expected = "\
NODE    STATE          READY  MODEL
node-a  online         yes    qwen4-35b
b       shutting_down  no     -          maintenance

2 calls waiting, 0 running
";
        assert_eq!(printed(|out| nodes(out, &answer)), expected);
    }

    #[test]
    fn a_node_in_error_says_why_and_what_to_do() {
        let node = |id: &str, phase: &str, cause: Value, times: u32, calls: bool| {
            json!({"id": id, "phase": phase, "ready": false, "loaded": null, "cause": cause,
                   "maintenance": id == "d", "never_ready": times, "calls_may_wake": calls})
        };
        let held = |mut node: Value| {
            node["held_off_until"] = json!(1_800_000_900_000_i64);
            node
        };
        let answer = json!({"waiting_calls": 0, "running_calls": 0, "nodes": [
            node("a", "error", json!("wake_timeout"), 0, true),
            node("b", "error_retry", json!("never_ready"), 1, true),
            node("c", "error", json!("never_ready"), 3, false),
            node("d", "shutting_down", Value::Null, 2, false),
            held(node("e", "error", json!("wake_timeout"), 0, true)),
            held(node("f", "error", json!("never_ready"), 2, true)),
        ]});
        let expected = "\
NODE  STATE          READY  MODEL
a     error          no     -      wake_timeout
b     error_retry    no     -      never ready 1 time in a row
c     error          no     -      never ready 3 times in a row: calls do not wake it any more, `deceneo-ctl wake` does
d     shutting_down  no     -      maintenance; never ready 2 times in a row
e     error          no     -      wake_timeout: calls do not wake it before 2027-01-15T08:15:00Z, `deceneo-ctl wake` does
f     error          no     -      never ready 2 times in a row: calls do not wake it before 2027-01-15T08:15:00Z, `deceneo-ctl wake` does

0 calls waiting, 0 running
";
        assert_eq!(printed(|out| nodes(out, &answer)), expected);
    }

    #[test]
    fn calls_are_a_table_where_the_unknown_is_a_dash() {
        let answer = json!({"calls": [
            {"received_at": 1_800_000_000_000_i64, "client": "alice", "class": "interactive",
             "model": "m", "node": "node-a", "first_byte_at": 1_800_000_001_250_i64,
             "finished_at": 1_800_000_061_990_i64, "tokens_in": 0, "tokens_out": 12,
             "outcome": "ok"},
            {"received_at": 1_800_000_000_000_i64, "client": "alice", "class": "batch",
             "model": "m", "node": null, "outcome": "pending"},
        ]});
        let expected = "\
RECEIVED              CLIENT  CLASS        MODEL  NODE    FIRST  TOTAL  IN  OUT  OUTCOME
2027-01-15T08:00:00Z  alice   interactive  m      node-a  1.2s   61.9s  0   12   ok
2027-01-15T08:00:00Z  alice   batch        m      -       -      -      -   -    pending
";
        assert_eq!(printed(|out| calls(out, &answer)), expected);
    }

    #[test]
    fn nothing_that_arrives_reaches_the_terminal_as_an_order() {
        let answer = json!({"calls": [{"client": "a\u{1b}[2J\r\nb\u{9b}c"}]});
        let text = printed(|out| calls(out, &answer));
        assert!(
            text.contains("a\u{fffd}[2J\u{fffd}\u{fffd}b\u{fffd}c"),
            "{text:?}"
        );
        let answer = json!({"nodes": [{"id": "x", "phase": "\u{7}"}]});
        let text = printed(|out| nodes(out, &answer));
        assert!(!text.contains('\u{7}'), "{text:?}");
    }
}

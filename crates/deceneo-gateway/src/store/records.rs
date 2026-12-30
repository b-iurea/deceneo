//! What is stored, and how a record becomes a row and a row a record.

use deceneo_proto::{ClientId, IdError, ModelId, NodeId, Telemetry, TrafficClass, UnixMs};
use rusqlite::types::Type;
use rusqlite::{Connection, Row, named_params};

use crate::nodes::phase_name;
use crate::routing::NodePhase;

/// Free text that comes from outside is cut to this many bytes.
const MAX_TEXT: usize = 256;

/// One call, from arrival to end. There is no field for what was said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallRecord {
    pub id: String,
    pub client: ClientId,
    pub class: TrafficClass,
    /// The model name the client asked for.
    pub requested: String,
    pub model: ModelId,
    pub node: Option<NodeId>,
    /// The path of the request, e.g. `/v1/chat/completions`.
    pub path: String,
    pub received_at: UnixMs,
    pub dispatched_at: Option<UnixMs>,
    pub first_byte_at: Option<UnixMs>,
    pub finished_at: Option<UnixMs>,
    /// The call had to wait for a node to wake or a model to load.
    pub cold_start: bool,
    pub preemptions: u8,
    pub tokens_in: Option<u64>,
    pub tokens_cached: Option<u64>,
    pub tokens_out: Option<u64>,
    pub outcome: Outcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pending,
    Ok,
    /// The node answered with this HTTP status.
    UpstreamError(u16),
    ClientGone,
    Expired,
    Unservable,
    NodeLost,
    /// The engine stopped before the end of its answer: the node is there, and
    /// the client has been told.
    AnswerCut,
    /// The gateway stopped before the call was over.
    GatewayRestarted,
}

impl Outcome {
    /// A stable word, the same in the database and in the control API.
    pub fn name(self) -> &'static str {
        outcome_to_sql(self).0
    }

    /// What the node answered, if it refused the call.
    pub fn upstream_status(self) -> Option<u16> {
        outcome_to_sql(self).1
    }
}

/// Something that happened to a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeEventRecord {
    pub node: NodeId,
    pub at: UnixMs,
    /// A short snake_case word: `phase_change`, `wol_sent`, ...
    pub kind: String,
    /// For a phase change, the names of the phases ([`phase_name`]).
    pub from: Option<String>,
    pub to: Option<String>,
    /// Why: a short, stable word.
    pub cause: String,
}

impl NodeEventRecord {
    /// A [`NodeEffect::Record`](crate::nodes::NodeEffect::Record) of a node.
    pub fn phase_change(
        node: NodeId,
        at: UnixMs,
        from: NodePhase,
        to: NodePhase,
        cause: &str,
    ) -> Self {
        Self {
            node,
            at,
            kind: "phase_change".to_owned(),
            from: Some(phase_name(from).to_owned()),
            to: Some(phase_name(to).to_owned()),
            cause: cause.to_owned(),
        }
    }
}

/// Names a node session; larger for later sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(pub u64);

/// One power-on of a node.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeSession {
    pub id: SessionId,
    pub node: NodeId,
    pub started_at: UnixMs,
    pub wake_reason: String,
    /// `None` while the session is open.
    pub ended_at: Option<UnixMs>,
    pub end_reason: Option<String>,
    /// `None`: not measured.
    pub energy_wh: Option<f64>,
}

/// A signed command that was sent to a node, and how it went. Recorded again
/// with the same `command_id` as it progresses: the last record stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRecord {
    pub command_id: String,
    pub node: NodeId,
    /// The kind of action: `shutdown`, `restart_service`, ...
    pub action: String,
    pub issued_at: UnixMs,
    pub delivered_at: Option<UnixMs>,
    /// `delivered`, `accepted`, `running`, `succeeded`, `failed`, `rejected`.
    pub status: String,
    pub updated_at: UnixMs,
    pub message: Option<String>,
}

/// What a node said about itself at some time.
#[derive(Debug, Clone, PartialEq)]
pub struct TelemetryRecord {
    pub node: NodeId,
    pub at: UnixMs,
    pub data: Telemetry,
}

pub(super) const CALL_COLUMNS: &str = "id, client, class, requested, model, node, path, received_at, \
    dispatched_at, first_byte_at, finished_at, cold_start, preemptions, tokens_in, \
    tokens_cached, tokens_out, outcome, upstream_status";

const CALL_VALUES: &str = ":id, :client, :class, :requested, :model, :node, :path, :received_at, \
    :dispatched_at, :first_byte_at, :finished_at, :cold_start, :preemptions, :tokens_in, \
    :tokens_cached, :tokens_out, :outcome, :upstream_status";

/// What a call that is already there becomes: the new record, every column. The
/// row is updated, not deleted and inserted, so it keeps its place among the
/// calls of the same millisecond.
pub(super) const CALL_UPSERT: &str = " ON CONFLICT (id) DO UPDATE SET client = excluded.client, \
    class = excluded.class, requested = excluded.requested, model = excluded.model, \
    node = excluded.node, path = excluded.path, received_at = excluded.received_at, \
    dispatched_at = excluded.dispatched_at, first_byte_at = excluded.first_byte_at, \
    finished_at = excluded.finished_at, cold_start = excluded.cold_start, \
    preemptions = excluded.preemptions, tokens_in = excluded.tokens_in, \
    tokens_cached = excluded.tokens_cached, tokens_out = excluded.tokens_out, \
    outcome = excluded.outcome, upstream_status = excluded.upstream_status";

/// Inserts the call; `on_conflict` says what to do if its id is taken (nothing
/// says: that is an error).
pub(super) fn insert_call(
    connection: &Connection,
    on_conflict: &str,
    call: &CallRecord,
) -> rusqlite::Result<()> {
    let (outcome, upstream_status) = outcome_to_sql(call.outcome);
    connection.execute(
        &format!("INSERT INTO calls ({CALL_COLUMNS}) VALUES ({CALL_VALUES}){on_conflict}"),
        named_params! {
            ":id": clip(&call.id),
            ":client": call.client.as_str(),
            ":class": class_name(call.class),
            ":requested": clip(&call.requested),
            ":model": call.model.as_str(),
            ":node": call.node.as_ref().map(NodeId::as_str),
            ":path": clip(&call.path),
            ":received_at": call.received_at.0,
            ":dispatched_at": call.dispatched_at.map(|at| at.0),
            ":first_byte_at": call.first_byte_at.map(|at| at.0),
            ":finished_at": call.finished_at.map(|at| at.0),
            ":cold_start": call.cold_start,
            ":preemptions": call.preemptions,
            ":tokens_in": call.tokens_in.and_then(count_to_sql),
            ":tokens_cached": call.tokens_cached.and_then(count_to_sql),
            ":tokens_out": call.tokens_out.and_then(count_to_sql),
            ":outcome": outcome,
            ":upstream_status": upstream_status,
        },
    )?;
    Ok(())
}

/// At most [`MAX_TEXT`] bytes, cut at a character boundary.
pub(super) fn clip(text: &str) -> &str {
    if text.len() <= MAX_TEXT {
        return text;
    }
    let mut end = MAX_TEXT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.get(..end).unwrap_or_default()
}

/// SQLite integers are signed 64 bit. A count beyond that is not a count that
/// can be stored: it is unknown, not a smaller number than the true one.
fn count_to_sql(count: u64) -> Option<i64> {
    i64::try_from(count).ok()
}

/// A session id is the next of a counter: it cannot reach 2^63, but a value
/// that did not fit would fail the write, not be changed into another id.
pub(super) fn session_id_to_sql(id: SessionId) -> rusqlite::Result<i64> {
    i64::try_from(id.0).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

/// A stable word, the same in the database and in the control API.
pub fn class_name(class: TrafficClass) -> &'static str {
    match class {
        TrafficClass::Interactive => "interactive",
        TrafficClass::Agent => "agent",
        TrafficClass::Batch => "batch",
        TrafficClass::System => "system",
    }
}

fn outcome_to_sql(outcome: Outcome) -> (&'static str, Option<u16>) {
    match outcome {
        Outcome::Pending => ("pending", None),
        Outcome::Ok => ("ok", None),
        Outcome::UpstreamError(status) => ("upstream_error", Some(status)),
        Outcome::ClientGone => ("client_gone", None),
        Outcome::Expired => ("expired", None),
        Outcome::Unservable => ("unservable", None),
        Outcome::NodeLost => ("node_lost", None),
        Outcome::AnswerCut => ("answer_cut", None),
        Outcome::GatewayRestarted => ("gateway_restarted", None),
    }
}

/// The last configuration received, as it was written then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedConfig {
    pub version: u64,
    pub saved_at: UnixMs,
    /// JSON.
    pub document: String,
}

/// What a value read from the database was expected to be.
#[derive(Debug, thiserror::Error)]
enum Unexpected {
    #[error("not a valid identifier")]
    Id(#[from] IdError),
    #[error("not a known {0}")]
    Word(&'static str),
}

fn bad(index: usize, error: Unexpected) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(error))
}

fn class_from_sql(index: usize, word: &str) -> rusqlite::Result<TrafficClass> {
    match word {
        "interactive" => Ok(TrafficClass::Interactive),
        "agent" => Ok(TrafficClass::Agent),
        "batch" => Ok(TrafficClass::Batch),
        "system" => Ok(TrafficClass::System),
        _ => Err(bad(index, Unexpected::Word("traffic class"))),
    }
}

fn outcome_from_sql(index: usize, word: &str, status: Option<u16>) -> rusqlite::Result<Outcome> {
    match (word, status) {
        ("pending", _) => Ok(Outcome::Pending),
        ("ok", _) => Ok(Outcome::Ok),
        ("upstream_error", Some(status)) => Ok(Outcome::UpstreamError(status)),
        ("client_gone", _) => Ok(Outcome::ClientGone),
        ("expired", _) => Ok(Outcome::Expired),
        ("unservable", _) => Ok(Outcome::Unservable),
        ("node_lost", _) => Ok(Outcome::NodeLost),
        ("answer_cut", _) => Ok(Outcome::AnswerCut),
        ("gateway_restarted", _) => Ok(Outcome::GatewayRestarted),
        _ => Err(bad(index, Unexpected::Word("outcome"))),
    }
}

fn count(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    let value: Option<i64> = row.get(index)?;
    Ok(value.and_then(|value| u64::try_from(value).ok()))
}

fn time(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<UnixMs>> {
    Ok(row.get::<_, Option<i64>>(index)?.map(UnixMs))
}

pub(super) fn call_from_row(row: &Row<'_>) -> rusqlite::Result<CallRecord> {
    let node: Option<String> = row.get(5)?;
    let class: String = row.get(2)?;
    let outcome: String = row.get(16)?;
    Ok(CallRecord {
        id: row.get(0)?,
        client: ClientId::new(row.get::<_, String>(1)?).map_err(|e| bad(1, e.into()))?,
        class: class_from_sql(2, &class)?,
        requested: row.get(3)?,
        model: ModelId::new(row.get::<_, String>(4)?).map_err(|e| bad(4, e.into()))?,
        node: node
            .map(NodeId::new)
            .transpose()
            .map_err(|e| bad(5, e.into()))?,
        path: row.get(6)?,
        received_at: UnixMs(row.get(7)?),
        dispatched_at: time(row, 8)?,
        first_byte_at: time(row, 9)?,
        finished_at: time(row, 10)?,
        cold_start: row.get(11)?,
        preemptions: row.get(12)?,
        tokens_in: count(row, 13)?,
        tokens_cached: count(row, 14)?,
        tokens_out: count(row, 15)?,
        outcome: outcome_from_sql(16, &outcome, row.get(17)?)?,
    })
}

/// A session id is never negative: a row that says otherwise is not read.
fn session_id(row: &Row<'_>) -> rusqlite::Result<u64> {
    let id: i64 = row.get(0)?;
    u64::try_from(id).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, id))
}

pub(super) fn session_from_row(row: &Row<'_>) -> rusqlite::Result<NodeSession> {
    Ok(NodeSession {
        id: SessionId(session_id(row)?),
        node: NodeId::new(row.get::<_, String>(1)?).map_err(|e| bad(1, e.into()))?,
        started_at: UnixMs(row.get(2)?),
        wake_reason: row.get(3)?,
        ended_at: time(row, 4)?,
        end_reason: row.get(5)?,
        energy_wh: row.get(6)?,
    })
}

pub(super) fn command_from_row(row: &Row<'_>) -> rusqlite::Result<CommandRecord> {
    Ok(CommandRecord {
        command_id: row.get(0)?,
        node: NodeId::new(row.get::<_, String>(1)?).map_err(|e| bad(1, e.into()))?,
        action: row.get(2)?,
        issued_at: UnixMs(row.get(3)?),
        delivered_at: time(row, 4)?,
        status: row.get(5)?,
        updated_at: UnixMs(row.get(6)?),
        message: row.get(7)?,
    })
}

pub(super) fn telemetry_from_row(row: &Row<'_>) -> rusqlite::Result<TelemetryRecord> {
    let data: String = row.get(2)?;
    Ok(TelemetryRecord {
        node: NodeId::new(row.get::<_, String>(0)?).map_err(|e| bad(0, e.into()))?,
        at: UnixMs(row.get(1)?),
        data: serde_json::from_str(&data).map_err(|_| bad(2, Unexpected::Word("sample")))?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn clip_cuts_on_a_character_boundary() {
        let long = "é".repeat(200); // 400 bytes
        let clipped = clip(&long);
        assert!(clipped.len() <= MAX_TEXT);
        assert!(clipped.chars().all(|c| c == 'é'));
        assert_eq!(clip("short"), "short");
    }
}

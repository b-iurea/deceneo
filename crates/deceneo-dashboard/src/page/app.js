// The page: asks for /api/overview again and again, and shows what it says.
//
// `render` draws everything from what is `kept`, in place, once a second and at
// each answer: elements are reused, and touched only where something changed.
// What comes from the gateway goes in as text, always.
//
// Times are those of the VM: every age is computed with its clock, carried
// forward from the last answer. The clock of the browser only says in which
// time zone to write them.

"use strict";

const REFRESH_MS = 2000;
const HIDDEN_REFRESH_MS = 15000;
const REQUEST_TIMEOUT_MS = 10000;
/** Without a new answer for this long, what is on screen is old. */
const OLD_AFTER_MS = 10000;
/** The gateway keeps one sample a minute: one older than this is not the last
 * of a node that goes on sending them. */
const OLD_SAMPLE_MS = 180000;
/** A sample may be this far ahead of the clock. Further, the clock of the VM has
 * been set back, and nobody knows how old the sample is. */
const CLOCK_SLACK_MS = 5000;
/** Entries of the lists of what is going on now. */
const MAX_NOW = 8;

const MISSING = "not available";
const NOTHING = "–";

// The words of the gateway, in plain English. One that is not here is shown as it is.

const PHASES = {
  off: ["off", "none"],
  waking: ["switching on", "info"],
  online: ["on", "good"],
  shutting_down: ["shutting down", "info"],
  unreachable: ["unreachable", "warn"],
  error: ["error", "bad"],
  error_retry: ["error, it can be tried again", "bad"],
};

const CAUSES = {
  wake_timeout: "It did not switch on in time.",
};

const WAKE_REASONS = {
  no_node_online: "a call arrived",
  node_late: "as a backup: the other node was late",
  waited_long: "a call had waited too long",
  queue_long: "too many calls in the queue",
  not_requested: "not asked for by the gateway",
};

const END_REASONS = {
  shutdown_completed: "switch-off completed",
  connection_lost: "connection lost",
  rebooted: "it rebooted",
  gateway_restarted: "not seen again after the gateway restarted",
  node_removed: "removed from the configuration",
  never_ready: "it was never ready",
  wake_timeout: "it did not switch on in time",
  operator_reset: "reset by the operator",
  "asked by the operator": "asked by the operator",
};

/** The agent writes these with a number of seconds in the middle. */
const IDLE_REASONS = [
  [/^no requests for (\d+) s$/, "idle for "],
  [/^no requests seen for (\d+) s$/, "no request seen for "],
  [/^llama-swap has not answered for (\d+) s$/, "llama-swap has not answered for "],
];

const CLASSES = {
  interactive: "interactive",
  agent: "agent",
  batch: "batch",
  system: "system",
};

const OUTCOMES = {
  // The gateway writes a call down when it arrives and when it is over: here
  // one that waits and one that runs look the same.
  pending: ["not finished", "info"],
  ok: ["succeeded", "good"],
  upstream_error: ["node error", "bad"],
  client_gone: ["left by the client", "warn"],
  expired: ["expired in the queue", "bad"],
  unservable: ["no node can serve it", "bad"],
  node_lost: ["node lost", "bad"],
  answer_cut: ["answer cut short", "bad"],
  gateway_restarted: ["interrupted by the gateway restart", "warn"],
};

const STATUSES = {
  delivered: ["delivered", "info"],
  accepted: ["accepted", "info"],
  running: ["running", "info"],
  succeeded: ["done", "good"],
  failed: ["failed", "bad"],
  rejected: ["rejected by the node", "bad"],
};

const ERRORS = {
  unreachable: "the gateway does not answer",
  // The gateway, or its database: from here it cannot be told.
  timeout: "no answer in time",
  broken_answer: "the answer of the gateway cannot be understood",
  database_unavailable: "the database of the gateway does not answer",
  gateway_stopping: "the gateway is stopping",
  invalid_token: "the token is not the one of the gateway",
  unknown_path: "the gateway is of an older version",
};

const PARTS = {
  nodes: "nodes",
  calls: "calls",
  sessions: "switch-ons",
  commands: "commands",
  telemetry: "readings",
  health: "health of the gateway",
};

// What is known.

/** The last good value of each part, and when the gateway was asked for it. */
const kept = {};
/** Of the last answer: its times, and what was missing in it. */
let last = null;
/** Why the last request to the dashboard itself has failed, if it has. */
let failure = null;

/** The time of the VM, now. */
function vmNow() {
  return last.now + (performance.now() - last.received);
}

function isCurrent(part) {
  return (
    failure === null &&
    last !== null &&
    kept[part] !== undefined &&
    !(part in last.errors) &&
    vmNow() - kept[part].at < OLD_AFTER_MS
  );
}

/** What is counted from a part that is not current stands still. */
function clockOf(part) {
  return isCurrent(part) ? vmNow() : kept[part].at;
}

// Numbers and times.

const NUMBER = new Intl.NumberFormat("en-GB", { maximumFractionDigits: 0 });
const TENTHS = new Intl.NumberFormat("en-GB", {
  minimumFractionDigits: 1,
  maximumFractionDigits: 1,
});
const SECOND = new Intl.DateTimeFormat("en-GB", { timeStyle: "medium" });
const MINUTE = new Intl.DateTimeFormat("en-GB", { timeStyle: "short" });
const DAY = new Intl.DateTimeFormat("en-GB", { day: "2-digit", month: "2-digit" });

const isNumber = (value) => typeof value === "number" && Number.isFinite(value);
/** Beyond this a browser has no dates, and to format one is an error. */
const LAST_TIME = 8.64e15;
const isTime = (value) => isNumber(value) && Math.abs(value) <= LAST_TIME;
const two = (number) => String(number).padStart(2, "0");

/** The time, or the day and the minute if it is not today. */
function time(at, format) {
  if (!isTime(at)) return NOTHING;
  const now = vmNow();
  const day = DAY.format(at);
  const isToday = isTime(now) && day === DAY.format(now);
  return isToday ? format.format(at) : `${day} ${MINUTE.format(at)}`;
}

/** A length in whole units. */
function length(ms) {
  if (!isNumber(ms) || ms < 0) return NOTHING;
  const seconds = Math.floor(ms / 1000);
  const minutes = Math.floor(seconds / 60);
  const hours = Math.floor(minutes / 60);
  if (minutes < 1) return `${seconds} s`;
  if (hours < 1) return `${minutes} min ${two(seconds % 60)} s`;
  if (hours < 24) return `${hours} h ${two(minutes % 60)} min`;
  return `${Math.floor(hours / 24)} d ${hours % 24} h`;
}

/** A length with tenths of a second, while they matter. */
function exactLength(ms) {
  return isNumber(ms) && ms >= 0 && ms < 59950 ? `${TENTHS.format(ms / 1000)} s` : length(ms);
}

function ago(ms) {
  const minutes = Math.floor(ms / 60000);
  // Two clocks that differ a little do not make a time to come.
  if (minutes < 1) return `${Math.max(0, Math.floor(ms / 1000))} s ago`;
  if (minutes < 60) return `${minutes} min ago`;
  if (minutes < 1440) return `${Math.floor(minutes / 60)} h ago`;
  const days = Math.floor(minutes / 1440);
  return days === 1 ? "1 day ago" : `${days} days ago`;
}

const between = (from, to) => (isNumber(from) && isNumber(to) ? to - from : null);

// Words.

const word = (words, code) => (Object.hasOwn(words, code) ? words[code] : String(code));
const toned = (words, code) => (Object.hasOwn(words, code) ? words[code] : [String(code), "none"]);

function wakeReason(reason) {
  const operator = /^operator: (.*)$/s.exec(reason);
  if (operator === null) return word(WAKE_REASONS, reason);
  const asked = "asked by the operator";
  return operator[1] === "asked by the operator" ? asked : `${asked}: ${operator[1]}`;
}

function endReason(reason) {
  for (const [pattern, text] of IDLE_REASONS) {
    const match = pattern.exec(reason);
    if (match !== null) return text + roundLength(Number(match[1]));
  }
  return word(END_REASONS, reason);
}

/** Seconds as whole minutes, if that is what they are. */
function roundLength(seconds) {
  return seconds >= 60 && seconds < 3600 && seconds % 60 === 0
    ? `${seconds / 60} min`
    : length(seconds * 1000);
}

// The document.

const byId = (id) => document.getElementById(id);
const part = (root, name) => root.querySelector(`[data-is="${name}"]`);

function setText(element, text) {
  if (element.textContent !== text) element.textContent = text;
}

function setTone(element, tone) {
  if (element.dataset.tone !== tone) element.dataset.tone = tone;
}

function setHidden(element, hidden) {
  // Not the property: an SVG element has none.
  if (element.hasAttribute("hidden") !== hidden) element.toggleAttribute("hidden", hidden);
}

/** Text that may be cut on screen: the whole of it is in the tooltip. */
function setLongText(element, text) {
  setText(element, text);
  if (element.title !== text) element.title = text;
}

/** A value, or that there is none. */
function setValue(element, text) {
  setText(element, text ?? MISSING);
  element.classList.toggle("missing", text === null);
}

/** Something could not be drawn the last time. */
let isBroken = false;

/** Draws a piece of the page. If it holds something this page does not expect,
 * the other pieces are drawn all the same. */
function attempt(draw) {
  try {
    draw();
  } catch (error) {
    isBroken = true;
    console.error(error);
  }
}

/** Makes the children of `parent` one for each item, in their order, and
 * reuses those that are there. */
function sync(parent, template, items, keyOf, fill) {
  const wanted = new Map(items.map((item) => [String(keyOf(item)), item]));
  const present = new Map();
  for (const child of [...parent.children]) {
    if (wanted.has(child.dataset.key)) present.set(child.dataset.key, child);
    else child.remove();
  }
  let place = parent.firstElementChild;
  for (const [key, item] of wanted) {
    let child = present.get(key);
    if (child === undefined) {
      child = byId(template).content.firstElementChild.cloneNode(true);
      child.dataset.key = key;
    }
    if (child === place) place = place.nextElementSibling;
    else parent.insertBefore(child, place);
    attempt(() => fill(child, item));
  }
}

/** Marks a section that shows something old, and says from when it is. */
function markOld(section, parts) {
  const old = last === null ? [] : parts.filter((name) => !isCurrent(name));
  section.classList.toggle("old", old.length > 0);
  const times = old.filter((name) => kept[name]).map((name) => kept[name].at);
  let note = "";
  if (times.length > 0) note = `old data, from ${time(Math.min(...times), SECOND)}`;
  else if (old.length > 0) note = "data never arrived";
  setText(section.querySelector(".note"), note);
}

/** The line that stands for a list with nothing in it. */
function setEmpty(section, name, isEmpty, text) {
  const line = section.querySelector(".empty");
  const known = kept[name] !== undefined;
  setHidden(line, known && !isEmpty);
  setText(line, known ? text : last === null ? "" : "Not available.");
}

// The sections.

function renderLink() {
  const old = Object.keys(PARTS).filter((name) => !isCurrent(name));
  const times = old.filter((name) => kept[name]).map((name) => kept[name].at);
  let text = "Updated";
  let tone = "good";
  let age = last === null ? null : last.at;
  if (failure !== null) {
    text = `${failure} Trying again by itself.`;
    tone = "bad";
  } else if (last === null) {
    text = "Waiting for the first data";
    tone = "none";
  } else if (!last.answering) {
    text = "The gateway does not answer. Trying again by itself.";
    tone = "bad";
  } else if (Object.keys(last.errors).length > 0) {
    text = `Something is missing: ${missing(last.errors)}.`;
    tone = "warn";
  } else if (old.length > 0) {
    text = "No new answer.";
    tone = "warn";
  } else if (kept.health.value.status !== "ok") {
    // A part that cannot be shown may have broken midway: then not all is new.
    const when = isBroken ? "Last update" : "Updated";
    text = `The gateway has a problem: it is written at the bottom of the page. ${when}`;
    tone = "warn";
  } else if (isBroken) {
    text = "Part of the data cannot be shown. Last update";
    tone = "warn";
  }
  if (old.length > 0) age = times.length > 0 ? Math.min(...times) : null;
  const how = old.length > 0 ? "Old data, " : "";
  setTone(byId("link"), tone);
  setText(byId("link-text"), text);
  setText(byId("link-age"), age === null ? "" : how + ago(vmNow() - age));
}

/** What is missing, by reason: "calls, commands (the token is wrong)". */
function missing(errors) {
  const reasons = new Map();
  for (const [name, code] of Object.entries(errors)) {
    reasons.set(code, [...(reasons.get(code) ?? []), word(PARTS, name)]);
  }
  return [...reasons]
    .map(([code, names]) => `${names.join(", ")} (${word(ERRORS, code)})`)
    .join("; ");
}

function renderNodes() {
  const section = byId("nodes");
  markOld(section, ["nodes"]);
  const nodes = kept.nodes?.value.nodes ?? [];
  setEmpty(section, "nodes", nodes.length === 0, "There is no node in the configuration.");
  sync(section.querySelector(".cards"), "node-card", nodes, (node) => node.id, fillNode);
}

function fillNode(card, node) {
  const [state, tone] = toned(PHASES, node.phase);
  const isOn = node.phase === "online";
  const sample = kept.telemetry?.value.find((sample) => sample.node === node.id);
  setText(part(card, "name"), node.id);
  setText(part(card, "state"), state);
  setTone(part(card, "state"), isOn && !node.ready ? "warn" : tone);
  setText(part(card, "detail"), nodeDetail(node, sample));

  let loaded = node.loaded;
  // What is loaded is known only of a node whose llama-swap answers, and of one
  // that is off. A node that does not answer may still have its model.
  if (loaded === null && (node.ready || node.phase === "off")) loaded = "none";
  setValue(part(card, "loaded"), loaded);

  const session = kept.sessions?.value.find((session) => session.node === node.id);
  let woken = null;
  if (session !== undefined) {
    const isOpen = session.ended_at === null;
    const end = isOpen ? clockOf("sessions") : session.ended_at;
    const lasted = length(between(session.started_at, end));
    woken = `${time(session.started_at, MINUTE)}, ${isOpen ? "for" : "lasted"} ${lasted}`;
  }
  setValue(part(card, "woken"), woken);
  setValue(part(card, "reason"), session === undefined ? null : wakeReason(session.wake_reason));
  const isOldSession = session !== undefined && !isCurrent("sessions");
  for (const name of ["woken", "reason"]) part(card, name).classList.toggle("old", isOldSession);
  fillSample(card, node, session, sample);
}

function nodeDetail(node, sample) {
  const lines = [];
  if (node.phase === "online") {
    lines.push(node.ready ? "Ready." : "Not ready: llama-swap does not answer.");
  } else {
    lines.push("Not ready.");
  }
  if (node.cause === "never_ready" || (node.cause === null && node.never_ready > 0)) {
    const times = node.never_ready === 1 ? "once" : `${node.never_ready} times in a row`;
    lines.push(`It switched on ${times} without ever being ready.`);
  } else if (node.cause !== null) {
    lines.push(word(CAUSES, node.cause));
  }
  if (node.maintenance) lines.push("In maintenance: it receives no calls.");
  else if (node.phase === "error" && !node.calls_may_wake) {
    lines.push('Calls no longer switch it on: "deceneo-ctl wake" is needed.');
  } else if (node.phase === "error" && isTime(node.held_off_until)) {
    lines.push(`Calls do not switch it on before ${time(node.held_off_until, MINUTE)}.`);
  } else if (node.phase === "off" || node.phase === "error_retry") {
    // Not a promise to make when the node has said that it cannot be woken.
    if (sample?.data?.wake_on_lan !== false) lines.push("It switches on at the first call.");
  }
  return lines.join(" ");
}

function fillSample(card, node, session, sample) {
  const data = sample?.data ?? {};
  let title = "No readings";
  let isOld = false;
  if (sample !== undefined) {
    const age = vmNow() - sample.at;
    const isOfNow = node.phase === "online" || node.phase === "shutting_down";
    const isOfBefore = session?.ended_at === null && sample.at < session.started_at;
    const isAhead = age < -CLOCK_SLACK_MS;
    isOld =
      !isOfNow || isOfBefore || isAhead || age > OLD_SAMPLE_MS || !isCurrent("telemetry");
    const at = time(sample.at, SECOND);
    title = `${isOld ? "Old readings" : "Readings"} from ${at}, ${ago(age)}`;
    if (isAhead) title = `Readings with a time that has not come yet: ${at}`;
  }
  part(card, "sample").classList.toggle("old", isOld);
  setText(part(card, "sampled"), title);

  const measure = (name, value, unit) =>
    setValue(part(card, name), isNumber(value) ? `${NUMBER.format(value)} ${unit}` : null);
  measure("cpu_temp", data.cpu_temp_c, "°C");
  measure("gpu_temp", data.gpu_temp_c, "°C");
  measure("gpu_busy", data.gpu_busy_percent, "%");
  measure("power", data.package_power_w, "W");
  setSpace(part(card, "memory"), part(card, "memory-bar"), data.mem_used_bytes, data.mem_total_bytes);

  // Not read at all, or read and none there, or some.
  let disks = data.disks ?? [{ mount: null }];
  if (disks.length === 0) disks = [{ mount: "" }];
  sync(part(card, "disks"), "disk-row", disks, (disk) => disk.mount, (row, disk) => {
    setLongText(part(row, "mount"), disk.mount ? `Disk ${disk.mount}` : "Disks");
    setSpace(part(row, "space"), part(row, "bar"), disk.used_bytes, disk.total_bytes);
    if (disk.mount === "") setValue(part(row, "space"), "none");
  });

  let wake = null;
  if (data.wake_on_lan === true) wake = "on";
  if (data.wake_on_lan === false) wake = "off: the node cannot be switched on again from here";
  setValue(part(card, "wake"), wake);
  setTone(part(card, "wake"), data.wake_on_lan === false ? "bad" : "none");
}

function setSpace(text, bar, used, total) {
  const known = isNumber(used) && isNumber(total) && total > 0;
  const gib = (bytes) => bytes / 2 ** 30;
  setValue(
    text,
    known ? `${NUMBER.format(gib(used))} of ${NUMBER.format(gib(total))} GiB` : null,
  );
  // An empty bar would be a zero.
  setHidden(bar, !known);
  const width = known ? `${((100 * used) / total).toFixed(1)}%` : "0";
  const fill = bar.firstElementChild;
  if (fill.getAttribute("width") !== width) fill.setAttribute("width", width);
}

function renderNow() {
  const section = byId("now");
  markOld(section, ["nodes"]);
  const now = kept.nodes?.value;
  const waiting = now?.waiting ?? [];
  const running = now?.running ?? [];
  const isUnknown = now !== undefined && (now.waiting === null || now.running === null);
  const none = isUnknown ? "Not available." : "No call is queued or running.";
  setEmpty(section, "nodes", waiting.length + running.length === 0, none);
  const since = kept.nodes === undefined ? 0 : clockOf("nodes") - kept.nodes.at;
  renderNowList("waiting", waiting, now?.waiting_calls, (row, call) => {
    setText(part(row, "class"), word(CLASSES, call.class));
    setText(part(row, "time"), `for ${length(call.waited_ms + since)}`);
  });
  renderNowList("running", running, now?.running_calls, (row, call) => {
    setText(part(row, "node"), `on ${call.node}`);
  });
}

function renderNowList(name, calls, count, fill) {
  const block = byId(name);
  setHidden(block, calls.length === 0);
  setText(block.querySelector(".count"), String(count ?? calls.length));
  const shown = calls.slice(0, MAX_NOW);
  sync(block.querySelector("ul"), `${name}-row`, shown, (call) => call.call, (row, call) => {
    setLongText(part(row, "model"), call.model);
    fill(row, call);
  });
  const more = (count ?? calls.length) - shown.length;
  setHidden(block.querySelector(".more"), more <= 0);
  setText(block.querySelector(".more"), more === 1 ? "and one more" : `and ${more} more`);
}

function renderCalls() {
  const section = byId("calls");
  markOld(section, ["calls"]);
  const calls = kept.calls?.value ?? [];
  setEmpty(section, "calls", calls.length === 0, "No calls yet.");
  setHidden(section.querySelector("table"), calls.length === 0);
  sync(section.querySelector("tbody"), "call-row", calls, (call) => call.id, fillCall);
}

function fillCall(row, call) {
  // Of a call that is not over, how long ago it arrived.
  const end = call.outcome === "pending" ? clockOf("calls") : call.finished_at;
  const after = (at) => exactLength(between(call.received_at, at));
  setText(part(row, "when"), time(call.received_at, SECOND));
  setLongText(part(row, "client"), call.client);
  setLongText(part(row, "requested"), call.requested);
  setLongText(part(row, "served"), call.model === call.requested ? "" : call.model);
  setText(part(row, "waited"), after(call.dispatched_at));
  setText(part(row, "first"), after(call.first_byte_at));
  setText(part(row, "total"), after(end));
  const tokens = [call.tokens_in, call.tokens_out];
  const counts = tokens.map((count) => (isNumber(count) ? NUMBER.format(count) : NOTHING));
  setText(part(row, "tokens"), counts.join(" / "));
  setText(part(row, "start"), call.cold_start ? "cold" : "");
  let [outcome, tone] = toned(OUTCOMES, call.outcome);
  if (call.upstream_status !== null) outcome += ` (${call.upstream_status})`;
  setLongText(part(row, "outcome"), outcome);
  setTone(part(row, "outcome"), tone);
}

function renderEvents() {
  const section = byId("events");
  markOld(section, ["sessions", "commands"]);
  const events = [];
  for (const session of kept.sessions?.value ?? []) {
    const { id, node } = session;
    if (session.ended_at !== null) {
      const code = session.end_reason ?? "";
      // Nobody follows it any more: that does not mean that it is off.
      const what = code === "node_removed" ? "no longer followed" : "off";
      const text = `${what}: ${endReason(code)}`;
      events.push({ key: `off ${id}`, at: session.ended_at, node, text, tone: "none" });
    }
    const text = `on: ${wakeReason(session.wake_reason)}`;
    events.push({ key: `on ${id}`, at: session.started_at, node, text, tone: "good" });
  }
  for (const command of kept.commands?.value ?? []) {
    const { command_id: id, updated_at: at, node, message } = command;
    const [status, tone] = toned(STATUSES, command.status);
    const text = `command ${command.action}: ${status}`;
    events.push({ key: `command ${id}`, at, node, text, tone, message });
  }
  events.sort((one, other) => other.at - one.at);
  // With one node there is no need to say which.
  const names = new Set(events.map((event) => event.node));
  for (const node of kept.nodes?.value.nodes ?? []) names.add(node.id);
  const name = kept.sessions === undefined ? "commands" : "sessions";
  setEmpty(section, name, events.length === 0, "Nothing yet.");
  sync(section.querySelector("ul"), "event-row", events, (event) => event.key, (row, event) => {
    setText(part(row, "when"), time(event.at, MINUTE));
    setText(part(row, "what"), event.text);
    setTone(part(row, "what"), event.tone);
    setText(part(row, "node"), names.size > 1 ? event.node : "");
    setText(part(row, "message"), event.message ?? "");
  });
}

function renderHealth() {
  const line = byId("health");
  markOld(line, ["health"]);
  if (kept.health === undefined) return;
  const { status, scheduler_running: isRunning, database } = kept.health.value;
  let gateway = "Gateway: working.";
  if (status !== "ok") gateway = "Gateway: it has a problem.";
  if (isRunning === false) gateway = "Gateway: the part that hands out the calls is stopped.";
  setText(part(line, "gateway"), gateway);
  setTone(part(line, "gateway"), status === "ok" ? "good" : "bad");
  const writing = database?.writable
    ? "Database: it can be written"
    : "Database: it cannot be written, calls go on but are not recorded";
  const numbers = [
    [database?.waiting_writes, "writes waiting"],
    [database?.failed_writes, "lost"],
    [database?.dropped_telemetry, "readings dropped"],
  ];
  const counts = numbers.map(
    ([count, what]) => `${what}: ${isNumber(count) ? NUMBER.format(count) : MISSING}`,
  );
  setText(part(line, "database"), `${writing}; ${counts.join(", ")}.`);
}

function render() {
  isBroken = false;
  for (const draw of [renderNodes, renderNow, renderCalls, renderEvents, renderHealth]) {
    attempt(draw);
  }
  // The last one: it says also how the others went.
  attempt(renderLink);
}

// The requests.

/** Of an answer, what it has replaces what was kept, and the rest stays. */
function keep(answer) {
  last = {
    now: answer.now,
    at: answer.at,
    received: performance.now(),
    answering: answer.answering,
    errors: answer.errors,
  };
  for (const name of Object.keys(PARTS)) {
    if (answer[name] === null) continue;
    // Who waits and who runs comes with the nodes.
    kept[name] = { at: answer.at, value: name === "nodes" ? answer : answer[name] };
  }
}

/** The button to sign out is there only when there is a sign-in, and then there
 * is no tunnel. */
const NO_ANSWER =
  byId("sign-out") === null
    ? "The dashboard does not answer: perhaps the tunnel is closed."
    : "The dashboard does not answer: the VM is stopped, or this device is not on the home network.";

let isAsking = false;
let timer = null;

async function refresh() {
  if (isAsking) return;
  isAsking = true;
  clearTimeout(timer);
  try {
    const signal = AbortSignal.timeout(REQUEST_TIMEOUT_MS);
    const response = await fetch("/api/overview", { signal });
    if (response.ok) {
      keep(await response.json());
      failure = null;
    } else if (response.status === 401) {
      failure = "The password is needed again.";
      // Without a session this leads to the sign-in.
      location.replace("/");
    } else {
      failure = `The dashboard answers with an error (${response.status}).`;
    }
  } catch {
    failure = NO_ANSWER;
  }
  isAsking = false;
  timer = setTimeout(refresh, document.hidden ? HIDDEN_REFRESH_MS : REFRESH_MS);
  render();
}

document.addEventListener("visibilitychange", () => {
  if (!document.hidden) refresh();
});
setInterval(render, 1000);
refresh();

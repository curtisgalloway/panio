// SPDX-FileCopyrightText: 2026 The Panio Authors
// SPDX-License-Identifier: Apache-2.0

//! Finite, read-only acquisition after an explicit receive cursor.

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

pub const MAX_TIMEOUT_MS: u64 = 3_600_000;
pub const MAX_BYTES: u64 = 1024 * 1024;
pub const MAX_OUTPUT_BYTES: u64 = 8 * 1024 * 1024;
pub const MIN_OUTPUT_BYTES: u64 = 4096;
const FINISH_RESERVE: u64 = 1024;
const DIAGNOSTIC_BUDGET: usize = 512;

pub struct Request {
    pub epoch: String,
    pub since: u64,
    pub timeout_ms: u64,
    pub max_bytes: u64,
    pub max_output_bytes: u64,
    pub follow: bool,
    pub pattern: Option<String>,
    /// Named literal fault patterns (name, pattern), in precedence order.
    pub faults: Vec<(String, String)>,
    pub include_pending: bool,
}

struct Acquired {
    records: Vec<Value>,
    bytes: Vec<u8>,
    pending: Vec<u8>,
    lines: Vec<Value>,
    prefix_unknown: bool,
    cursor: u64,
    /// Encoded JSON lengths of the elements of `records`, `lines` and
    /// `pending`, summed, so the result's size is known without encoding it.
    records_len: u64,
    lines_len: u64,
    pending_len: u64,
}

/// What appending one receive record would do, worked out without changing
/// the acquisition: a record that does not fit the output budget is refused
/// at the cost of that record alone, not of everything acquired before it.
struct Step {
    record: Value,
    record_len: u64,
    cursor: u64,
    raw: Vec<u8>,
    /// Lines the record completes, in order.
    lines: Vec<Value>,
    lines_len: u64,
    /// Where the bytes after the record's last newline start; 0 if it has none.
    tail: usize,
}

#[derive(Default)]
struct Diagnostics {
    values: Vec<Value>,
    count: usize,
    raw_length: usize,
    raw_bytes: usize,
    truncated: bool,
    raw_truncated: bool,
}

impl Diagnostics {
    fn push(&mut self, mut note: Value) {
        self.count += 1;
        self.truncated |= note["diagnostics_truncated"] == true;
        let raw_length = note["raw_length"]
            .as_u64()
            .map(|n| n as usize)
            .unwrap_or_else(|| note["raw_bytes"].as_array().map_or(0, Vec::len));
        self.raw_length = self.raw_length.saturating_add(raw_length);
        let mut raw_bytes = note["raw_bytes"].as_array().map_or(0, Vec::len);
        self.raw_truncated |= note["raw_truncated"] == true || raw_bytes < raw_length;
        if encoded_len(&note) > DIAGNOSTIC_BUDGET as u64 / 2 {
            let kind: String = note["kind"]
                .as_str()
                .unwrap_or("diagnostic")
                .chars()
                .take(64)
                .collect();
            let message: String = note["message"]
                .as_str()
                .unwrap_or("diagnostic details truncated")
                .chars()
                .take(64)
                .collect();
            let raw: Vec<Value> = note["raw_bytes"]
                .as_array()
                .map(|b| b.iter().take(16).cloned().collect())
                .unwrap_or_default();
            raw_bytes = raw.len();
            note = json!({"kind":kind,"message":message,"raw_bytes":raw,
                "raw_length":raw_length,"raw_truncated":raw_bytes < raw_length,
                "diagnostics_truncated":true});
            self.truncated = true;
            self.raw_truncated |= raw_bytes < raw_length;
        }
        if encoded_len(&self.values) + encoded_len(&note) + 1 > DIAGNOSTIC_BUDGET as u64 {
            self.truncated = true;
            self.raw_truncated |= raw_length > 0;
        } else {
            self.raw_bytes += raw_bytes;
            self.values.push(note);
        }
    }
}

fn encoded_len(value: &impl serde::Serialize) -> u64 {
    serde_json::to_vec(value)
        .expect("JSON values serialize")
        .len() as u64
}

/// Encoded length of a byte as a JSON number.
fn byte_len(byte: u8) -> u64 {
    match byte {
        0..=9 => 1,
        10..=99 => 2,
        _ => 3,
    }
}

/// Encoded length of a JSON array of `count` elements whose own encoded
/// lengths sum to `elements`.
fn array_len(count: usize, elements: u64) -> u64 {
    2 + elements + (count as u64).saturating_sub(1)
}

struct ResultMeta {
    started_at_ms: u64,
    finished_at_ms: u64,
    elapsed_ms: u64,
    next_record_bytes: Option<usize>,
    required_output_bytes: Option<u64>,
    /// The fault rule that ended the wait, as `{name, pattern, offset}`.
    fault: Option<Value>,
}

fn fault_value(name: &str, pattern: &str, offset: u64) -> Value {
    json!({"name":name, "pattern":pattern, "offset":offset})
}

/// Earliest literal hit in `bytes` among `--pattern` (`None` index) and the
/// fault rules. Offsets are byte indexes into `bytes`. Ties keep the first
/// candidate checked, so the caller's explicit pattern beats a fault and
/// faults resolve in the order given.
fn earliest_match(request: &Request, bytes: &[u8]) -> Option<(usize, Option<usize>)> {
    let find = |needle: &str| {
        bytes
            .windows(needle.len())
            .position(|w| w == needle.as_bytes())
    };
    let mut best = request.pattern.as_deref().and_then(find).map(|o| (o, None));
    for (i, (_, pattern)) in request.faults.iter().enumerate() {
        if let Some(o) = find(pattern) {
            if best.is_none_or(|(b, _)| o < b) {
                best = Some((o, Some(i)));
            }
        }
    }
    best
}

fn result(
    request: &Request,
    acquired: &Acquired,
    status: &str,
    notes: &Diagnostics,
    meta: &ResultMeta,
) -> Value {
    result_of(
        request,
        acquired.cursor,
        acquired.bytes.len(),
        &acquired.records,
        &acquired.lines,
        &acquired.pending,
        status,
        notes,
        meta,
    )
}

/// The encoded length of `result` for `acquired` with `step` appended, found
/// without encoding the records, lines and pending bytes again: each is
/// measured once, when it is acquired. Encoding the whole result for every
/// record made a wait quadratic in the records it acquired, and a serial
/// adapter that delivers a byte or two per read makes thousands of them.
fn result_len(
    request: &Request,
    acquired: &Acquired,
    step: &Step,
    status: &str,
    notes: &Diagnostics,
    meta: &ResultMeta,
) -> u64 {
    let (pending_count, pending_len) = if step.lines.is_empty() {
        (
            acquired.pending.len() + step.raw.len(),
            acquired.pending_len + step.raw.iter().copied().map(byte_len).sum::<u64>(),
        )
    } else {
        let tail = &step.raw[step.tail..];
        (tail.len(), tail.iter().copied().map(byte_len).sum())
    };
    let shell = encoded_len(&result_of(
        request,
        step.cursor,
        acquired.bytes.len() + step.raw.len(),
        &[],
        &[],
        &[],
        status,
        notes,
        meta,
    ));
    let pending = if request.include_pending {
        array_len(pending_count, pending_len) - 2
    } else {
        0
    };
    shell
        + array_len(
            acquired.records.len() + 1,
            acquired.records_len + step.record_len,
        )
        - 2
        + array_len(
            acquired.lines.len() + step.lines.len(),
            acquired.lines_len + step.lines_len,
        )
        - 2
        + pending
}

#[allow(clippy::too_many_arguments)]
fn result_of(
    request: &Request,
    cursor: u64,
    received: usize,
    records: &[Value],
    lines: &[Value],
    pending: &[u8],
    status: &str,
    notes: &Diagnostics,
    meta: &ResultMeta,
) -> Value {
    json!({
        "type":"result", "status":status, "epoch":request.epoch,
        "since":request.since, "through_rx_seq":cursor,
        "started_at_ms":meta.started_at_ms,"finished_at_ms":meta.finished_at_ms,
        "elapsed_ms":meta.elapsed_ms,
        "raw_bytes":received + notes.raw_bytes,
        "raw_length":received.saturating_add(notes.raw_length),
        "received_bytes":received,"records":records,
        "complete_lines":lines,
        "pending":if request.include_pending { Some(pending) } else { None },
        "diagnostics":notes.values,"diagnostic_count":notes.count,
        "diagnostics_truncated":notes.truncated,"raw_truncated":notes.raw_truncated,
        "fault":meta.fault, "fault_rules":request.faults.iter().map(|(n, _)| n).collect::<Vec<_>>(),
        "next_record_bytes":meta.next_record_bytes,"required_output_bytes":meta.required_output_bytes,
        "command_execution":"not_assessed"
    })
}

impl Acquired {
    fn new(since: u64) -> Self {
        Self {
            records: vec![],
            bytes: vec![],
            pending: vec![],
            lines: vec![],
            cursor: since,
            prefix_unknown: since > 0,
            records_len: 0,
            lines_len: 0,
            pending_len: 0,
        }
    }

    /// Work out what appending `record` would do; `commit` does it.
    fn step(&self, record: &Value) -> Result<Step> {
        let raw = record
            .get("bytes")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("receive record has no raw bytes"))?
            .iter()
            .map(|byte| {
                byte.as_u64()
                    .and_then(|n| u8::try_from(n).ok())
                    .ok_or_else(|| anyhow!("invalid raw byte"))
            })
            .collect::<Result<Vec<u8>>>()?;
        let cursor = record["rx_seq"]
            .as_u64()
            .ok_or_else(|| anyhow!("receive record has no cursor"))?;
        let mut lines = Vec::new();
        let mut lines_len = 0;
        let mut tail = 0;
        for (i, _) in raw.iter().enumerate().filter(|(_, &b)| b == b'\n') {
            let mut bytes = if lines.is_empty() {
                self.pending.clone()
            } else {
                vec![]
            };
            bytes.extend_from_slice(&raw[tail..=i]);
            let prefix_unknown = lines.is_empty() && self.prefix_unknown;
            let line = json!({"type": "line", "through_rx_seq": record["rx_seq"], "prefix_unknown": prefix_unknown, "bytes": bytes});
            lines_len += encoded_len(&line);
            lines.push(line);
            tail = i + 1;
        }
        Ok(Step {
            record_len: encoded_len(record),
            record: record.clone(),
            cursor,
            raw,
            lines,
            lines_len,
            tail,
        })
    }

    fn commit(&mut self, step: Step) {
        self.bytes.extend_from_slice(&step.raw);
        if step.lines.is_empty() {
            self.pending_len += step.raw.iter().copied().map(byte_len).sum::<u64>();
            self.pending.extend_from_slice(&step.raw);
        } else {
            self.prefix_unknown = false;
            self.pending = step.raw[step.tail..].to_vec();
            self.pending_len = self.pending.iter().copied().map(byte_len).sum();
        }
        self.lines_len += step.lines_len;
        self.lines.extend(step.lines);
        self.cursor = step.cursor;
        self.records_len += step.record_len;
        self.records.push(step.record);
    }
}

/// Readers are injected so the same acquisition loop is tested against finite
/// fixtures and used with the journal and authenticated daemon status.
pub fn run(
    request: &Request,
    mut read: impl FnMut(u64, u64) -> Result<Value>,
    mut health: impl FnMut(Duration) -> Result<Value>,
    mut emit: impl FnMut(&Value) -> Result<()>,
) -> Result<Value> {
    if request.timeout_ms > MAX_TIMEOUT_MS
        || request.max_bytes == 0
        || request.max_bytes > MAX_BYTES
        || !(MIN_OUTPUT_BYTES..=MAX_OUTPUT_BYTES).contains(&request.max_output_bytes)
    {
        return Err(anyhow!(
            "wait requires timeout <= {MAX_TIMEOUT_MS} ms, 1..={MAX_BYTES} raw bytes, and {MIN_OUTPUT_BYTES}..={MAX_OUTPUT_BYTES} output bytes"
        ));
    }
    if request.epoch.is_empty()
        || request.pattern.as_ref().is_some_and(String::is_empty)
        || request
            .faults
            .iter()
            .any(|(name, pattern)| name.is_empty() || pattern.is_empty())
    {
        return Err(anyhow!(
            "epoch, a supplied pattern and every fault rule must be nonempty"
        ));
    }
    let started_at_ms = crate::capture::now_ms();
    let start = Instant::now();
    let deadline = start + Duration::from_millis(request.timeout_ms);
    let mut acquired = Acquired::new(request.since);
    let mut diagnostics = Diagnostics::default();
    let mut pending_diagnostics = Vec::<Value>::new();
    let mut generation = None;
    let mut should_read = true;
    let mut first_read = true;
    let mut emitted_bytes = 0;
    let mut meta = ResultMeta {
        started_at_ms,
        finished_at_ms: started_at_ms,
        elapsed_ms: u64::MAX,
        next_record_bytes: Some(usize::MAX),
        required_output_bytes: Some(u64::MAX),
        fault: request
            .faults
            .iter()
            .map(|(name, pattern)| fault_value(name, pattern, u64::MAX))
            .max_by_key(encoded_len),
    };
    if encoded_len(&result(
        request,
        &acquired,
        "daemon_unavailable",
        &Diagnostics::default(),
        &meta,
    )) + 1
        + FINISH_RESERVE
        > request.max_output_bytes
    {
        return Err(anyhow!(
            "receive boundary metadata exceeds the output byte budget"
        ));
    }
    let mut next_record_bytes = None;
    let mut required_output_bytes = None;
    let status = 'acquire: loop {
        // Status exposes the live RX counter before capture persists it. Do
        // not ask the journal for that boundary until its watermark catches
        // up: even the epoch checkpoint may not exist yet during startup.
        let mut preflight = None;
        if first_read {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let timeout = if request.timeout_ms == 0 {
                Duration::from_millis(250)
            } else {
                if remaining.is_zero() {
                    break "timeout";
                }
                remaining.min(Duration::from_millis(250))
            };
            let state = health(timeout);
            // A slow or timed-out status request must not open the journal
            // after the deadline and turn capture lag into a false gap.
            if request.timeout_ms > 0 && Instant::now() >= deadline {
                break "timeout";
            }
            let behind = state.as_ref().is_ok_and(|s| {
                s["health"]["epoch"].as_str() == Some(request.epoch.as_str())
                    && s["connected"] == true
                    && s["health"]["capture_alive"] == true
                    && s["health"]["evidence_error"].is_null()
                    && s["health"]["last_rx_seq"]
                        .as_u64()
                        .is_some_and(|seq| seq >= request.since)
                    && s["health"]["evidence_through_seq"]
                        .as_u64()
                        .is_some_and(|seq| seq < request.since)
            });
            if behind {
                should_read = false;
                pending_diagnostics = vec![json!({"kind":"capture_pending",
                    "message":"received cursor is ahead of the persisted journal"})];
                preflight = Some(state);
            } else {
                first_read = false;
                should_read = true;
            }
        }
        let envelope = match if should_read {
            read(
                acquired.cursor,
                request.max_bytes - acquired.bytes.len() as u64,
            )
        } else {
            Ok(json!({"records":[]}))
        } {
            Ok(value) => value,
            Err(e) => {
                diagnostics.push(json!({"kind":"read_error", "message":e.to_string()}));
                break "read_error";
            }
        };
        if should_read {
            pending_diagnostics.clear();
        }
        if let Some(notes) = envelope["diagnostics"].as_array() {
            for note in notes {
                if matches!(
                    note["kind"].as_str(),
                    Some("incomplete_tail" | "capture_pending")
                ) {
                    pending_diagnostics.push(note.clone());
                } else {
                    diagnostics.push(note.clone());
                }
            }
        }
        if let Some(records) = envelope["records"].as_array() {
            for record in records {
                if request.timeout_ms > 0 && Instant::now() >= deadline {
                    break 'acquire "timeout";
                }
                let Some(seq) = record["rx_seq"].as_u64() else {
                    diagnostics
                        .push(json!({"kind":"read_error", "message":"invalid receive sequence"}));
                    break 'acquire "read_error";
                };
                if record["epoch"].as_str() != Some(request.epoch.as_str())
                    || seq <= acquired.cursor
                {
                    diagnostics.push(json!({"kind":"read_error", "message":"journal returned data outside the requested receive boundary"}));
                    break 'acquire "read_error";
                }
                let Some(raw) = record["bytes"].as_array() else {
                    diagnostics
                        .push(json!({"kind":"read_error", "message":"invalid receive bytes"}));
                    break 'acquire "read_error";
                };
                let raw_len = raw.len();
                if acquired.bytes.len() + raw_len > request.max_bytes as usize {
                    next_record_bytes = Some(raw_len);
                    break 'acquire "cap";
                }
                let step = match acquired.step(record) {
                    Ok(step) => step,
                    Err(e) => {
                        diagnostics.push(json!({"kind":"read_error", "message":e.to_string()}));
                        break 'acquire "read_error";
                    }
                };
                let event_bytes: u64 = if request.follow {
                    step.lines_len + step.lines.len() as u64
                } else {
                    0
                };
                let required = emitted_bytes
                    + event_bytes
                    + 1
                    + FINISH_RESERVE
                    + result_len(
                        request,
                        &acquired,
                        &step,
                        "daemon_unavailable",
                        &Diagnostics::default(),
                        &meta,
                    );
                if required > request.max_output_bytes {
                    next_record_bytes = Some(raw_len);
                    required_output_bytes = Some(required);
                    break 'acquire "cap";
                }
                if request.follow {
                    for line in &step.lines {
                        emit(line)?;
                    }
                }
                emitted_bytes += event_bytes;
                acquired.commit(step);
            }
        }
        if envelope["gap"] == true {
            break "gap";
        }
        if envelope["epoch_missing"] == true {
            break "epoch_missing";
        }
        if diagnostics.count > 0 {
            break "capture_error";
        }
        // Check the process/connection even if acquired bytes contain the
        // pattern: an interrupted acquisition must remain explicit.
        let remaining = deadline.saturating_duration_since(Instant::now());
        if request.timeout_ms > 0 && remaining.is_zero() {
            break "timeout";
        }
        let health_timeout = if request.timeout_ms == 0 {
            Duration::from_millis(250)
        } else {
            remaining.min(Duration::from_millis(250))
        };
        let state = match preflight.unwrap_or_else(|| health(health_timeout)) {
            Ok(value) => value,
            Err(e) => {
                let timed_out = e.chain().any(|cause| {
                    cause
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
                });
                if timed_out && request.timeout_ms > 0 && Instant::now() >= deadline {
                    break "timeout";
                }
                diagnostics.push(json!({"kind":"daemon_unavailable", "message":e.to_string()}));
                break "daemon_unavailable";
            }
        };
        if request.timeout_ms > 0 && Instant::now() >= deadline {
            break "timeout";
        }
        if state["health"]["epoch"].as_str() != Some(request.epoch.as_str()) {
            break if state["health"]["epoch"].is_null() {
                "unsupported"
            } else {
                "epoch_changed"
            };
        }
        if state["connected"] != true {
            break "disconnected";
        }
        if state["health"]["capture_alive"] == false || !state["health"]["evidence_error"].is_null()
        {
            diagnostics
                .push(json!({"kind":"capture_error", "message":state["health"]["evidence_error"]}));
            break "capture_error";
        }
        let current_generation = state["health"]["connection_generation"].as_u64();
        if acquired
            .records
            .iter()
            .any(|r| r["connection_generation"].as_u64() != current_generation)
        {
            break "reconnected";
        }
        if generation.is_some() && current_generation != generation {
            break "reconnected";
        }
        generation = current_generation;
        match earliest_match(request, &acquired.bytes) {
            Some((_, None)) => break "matched",
            Some((offset, Some(i))) => {
                let (name, pattern) = &request.faults[i];
                meta.fault = Some(fault_value(name, pattern, offset as u64));
                break "fault";
            }
            None => {}
        }
        if envelope["capped"] == true || acquired.bytes.len() as u64 == request.max_bytes {
            break "cap";
        }
        if Instant::now() >= deadline {
            break "timeout";
        }
        should_read = state["health"]["evidence_through_seq"]
            .as_u64()
            .is_none_or(|seq| seq > acquired.cursor);
        std::thread::sleep(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(50)),
        );
    };
    for note in pending_diagnostics {
        diagnostics.push(note);
    }
    if status != "fault" {
        meta.fault = None;
    }
    meta.finished_at_ms = crate::capture::now_ms();
    meta.elapsed_ms = start.elapsed().as_millis() as u64;
    meta.next_record_bytes = next_record_bytes;
    meta.required_output_bytes = required_output_bytes;
    let output = result(request, &acquired, status, &diagnostics, &meta);
    if emitted_bytes + encoded_len(&output) + 1 > request.max_output_bytes {
        return Err(anyhow!("wait output byte budget accounting failed"));
    }
    Ok(output)
}

/// Read daemon status without pruning discovery files or opening serial ports.
fn interface_health(interface: &str, timeout: Duration) -> Result<Value> {
    use std::io::Read;
    let path = crate::daemon::runtime_dir()?.join("daemon.json");
    let discovery: crate::daemon::Discovery = serde_json::from_slice(&std::fs::read(path)?)?;
    let pid = i32::try_from(discovery.pid).map_err(|_| anyhow!("invalid daemon pid"))?;
    if !crate::platform::pid_alive(pid) {
        return Err(anyhow!("serialcap process is not live"));
    }
    let encoded: String = interface.bytes().map(|b| format!("%{b:02X}")).collect();
    // The client's default connect timeout takes precedence over a request
    // deadline. Bound it explicitly so an absent listener cannot wait 30 s.
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(timeout)
        .timeout_read(timeout)
        .timeout_write(timeout)
        .build();
    let mut req = agent
        .get(&format!(
            "http://127.0.0.1:{}/status?interface={encoded}",
            discovery.port
        ))
        .timeout(timeout);
    if let Some(token) = discovery.token {
        req = req.set("Authorization", &format!("Bearer {token}"));
    }
    let mut bytes = Vec::new();
    req.call()?
        .into_reader()
        .take(65537)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 65536 {
        return Err(anyhow!("serial status exceeds 64 KiB"));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

/// One supported wait command; complete lines can be delivered as NDJSON.
pub fn cmd_wait(interface: String, request: Request) -> Result<()> {
    use std::io::Write;
    let dir = crate::capture::interface_dir(&crate::capture::capture_dir()?, &interface);
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    let result = run(
        &request,
        |since, max_bytes| {
            Ok(serde_json::to_value(crate::evidence::read(
                &dir,
                Some(&request.epoch),
                Some(since),
                max_bytes,
            )?)?)
        },
        |timeout| interface_health(&interface, timeout),
        |line| {
            writeln!(output, "{line}")?;
            output.flush()?;
            Ok(())
        },
    )?;
    writeln!(output, "{result}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request(pattern: Option<&str>, max_bytes: u64) -> Request {
        Request {
            epoch: "capture-a".into(),
            since: 10,
            timeout_ms: 0,
            max_bytes,
            max_output_bytes: MAX_OUTPUT_BYTES,
            follow: true,
            pattern: pattern.map(str::to_string),
            faults: vec![],
            include_pending: true,
        }
    }
    fn healthy() -> Value {
        json!({"connected":true,"health":{"epoch":"capture-a","connection_generation":1,"capture_alive":true,"evidence_through_seq":12}})
    }
    fn record(seq: u64, bytes: &[u8]) -> Value {
        json!({"epoch":"capture-a","rx_seq":seq,"connection_generation":1,"rx_at_ms":123,"captured_at_ms":124,"bytes":bytes})
    }
    #[test]
    fn timeout_preserves_raw_faults_complete_lines_and_pending() {
        let mut emitted = vec![];
        let result = run(
            &request(Some("done"), 64),
            |since, cap| {
                assert_eq!((since, cap), (10, 64));
                Ok(json!({"records":[record(11,b"fault\xff\npartial")]}))
            },
            |_| Ok(healthy()),
            |line| {
                emitted.push(line.clone());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(result["status"], "timeout");
        assert_eq!(
            result["records"][0]["bytes"],
            json!(b"fault\xff\npartial".to_vec())
        );
        assert_eq!(emitted[0]["bytes"], json!(b"fault\xff\n".to_vec()));
        assert_eq!(result["pending"], json!(b"partial".to_vec()));
    }
    #[test]
    fn matching_across_immutable_chunks_uses_only_fresh_bytes() {
        let result = run(
            &request(Some("done"), 64),
            |_, _| Ok(json!({"records":[record(11,b"do"),record(12,b"ne")]})),
            |_| Ok(healthy()),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(result["status"], "matched");
        assert_eq!(result["through_rx_seq"], 12);
        let invalid = run(
            &request(Some("done"), 64),
            |_, _| Ok(json!({"records":[record(10,b"done")]})),
            |_| Ok(healthy()),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(invalid["status"], "read_error");
    }
    #[test]
    fn cap_and_failed_daemon_keep_acquired_records() {
        for expected in ["cap", "daemon_unavailable"] {
            let result = run(
                &request(None, 4),
                |_, _| Ok(json!({"records":[record(11,b"oops")],"capped":true})),
                |_| {
                    if expected == "cap" {
                        Ok(healthy())
                    } else {
                        Err(anyhow!("daemon gone"))
                    }
                },
                |_| Ok(()),
            )
            .unwrap();
            assert_eq!(result["status"], expected);
            assert_eq!(result["raw_bytes"], 4);
            assert_eq!(result["records"].as_array().unwrap().len(), 1);
        }
    }
    #[test]
    fn disconnect_epoch_and_gap_are_explicit() {
        for (state, envelope, expected) in [
            (
                json!({"connected":false,"health":{"epoch":"capture-a"}}),
                json!({"records":[]}),
                "disconnected",
            ),
            (
                json!({"connected":true,"health":{"epoch":"capture-b"}}),
                json!({"records":[]}),
                "epoch_changed",
            ),
            (
                healthy(),
                json!({"records":[record(12,b"late")],"gap":true}),
                "gap",
            ),
        ] {
            let result = run(
                &request(None, 64),
                |_, _| Ok(envelope.clone()),
                |_| Ok(state.clone()),
                |_| Ok(()),
            )
            .unwrap();
            assert_eq!(result["status"], expected);
        }
    }

    fn ahead() -> Value {
        json!({"records":[],"gap":true,"diagnostics":[
            {"kind":"cursor_ahead","message":"cursor ahead"},
            {"kind":"gap","message":"receive history gap"},
            {"kind":"capture_pending","message":"append pending"}
        ]})
    }

    fn lagging() -> Value {
        let mut state = healthy();
        state["health"]["last_rx_seq"] = json!(10);
        state["health"]["evidence_through_seq"] = json!(9);
        state
    }

    #[test]
    fn live_boundary_waits_for_journal_and_reads_when_it_reaches_the_boundary() {
        let mut req = request(Some("done"), 64);
        req.timeout_ms = 1000;
        let mut reads = 0;
        let mut probes = 0;
        let probes_seen = std::cell::Cell::new(0);
        let output = run(
            &req,
            |since, _| {
                assert_eq!(since, 10);
                reads += 1;
                assert!(probes_seen.get() >= 3, "journal read before catch-up");
                Ok(json!({"records":[record(11, b"done")]}))
            },
            |_| {
                probes += 1;
                probes_seen.set(probes);
                let mut state = lagging();
                if probes >= 3 {
                    state["health"]["evidence_through_seq"] = json!(10);
                }
                Ok(state)
            },
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(output["status"], "matched", "{output}");
        assert_eq!(output["through_rx_seq"], 11);
        assert_eq!(reads, 1, "do not read while capture is behind");
        assert!(output["diagnostics"].as_array().unwrap().is_empty());
    }

    #[test]
    fn boundary_catch_up_deadline_is_timeout_not_gap() {
        for timeout_ms in [0, 60] {
            let mut req = request(Some("done"), 64);
            req.timeout_ms = timeout_ms;
            let mut reads = 0;
            let output = run(
                &req,
                |_, _| {
                    reads += 1;
                    Ok(ahead())
                },
                |_| Ok(lagging()),
                |_| Ok(()),
            )
            .unwrap();
            assert_eq!(output["status"], "timeout", "{output}");
            assert_eq!(output["through_rx_seq"], 10);
            assert_eq!(reads, 0);
            assert_eq!(output["diagnostics"][0]["kind"], "capture_pending");
        }
    }

    #[test]
    fn preflight_deadline_never_reads_a_still_lagging_journal() {
        for initial_lag in [false, true] {
            let mut req = request(None, 64);
            req.timeout_ms = 80;
            let mut probes = 0;
            let output = run(
                &req,
                |_, _| panic!("journal must not be read after preflight exhausts deadline"),
                |remaining| {
                    probes += 1;
                    if initial_lag && probes == 1 {
                        return Ok(lagging());
                    }
                    std::thread::sleep(remaining + Duration::from_millis(5));
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "health probe exhausted deadline",
                    )
                    .into())
                },
                |_| Ok(()),
            )
            .unwrap();
            assert_eq!(output["status"], "timeout", "{output}");
            if initial_lag {
                assert_eq!(output["diagnostics"][0]["kind"], "capture_pending");
            }
        }
    }

    #[test]
    fn catch_up_does_not_hide_real_faults_or_invalid_boundaries() {
        for (state, envelope, expected) in [
            (
                {
                    let mut s = lagging();
                    s["health"]["last_rx_seq"] = json!(9);
                    s
                },
                ahead(),
                "gap",
            ),
            (
                {
                    let mut s = lagging();
                    s["health"]["epoch"] = json!("other");
                    s
                },
                json!({"records":[]}),
                "epoch_changed",
            ),
            (
                {
                    let mut s = lagging();
                    s["health"]["capture_alive"] = json!(false);
                    s
                },
                json!({"records":[]}),
                "capture_error",
            ),
            (
                {
                    let mut s = lagging();
                    s["health"]["evidence_error"] = json!("write failed");
                    s
                },
                json!({"records":[]}),
                "capture_error",
            ),
            (
                {
                    let mut s = lagging();
                    s["connected"] = json!(false);
                    s
                },
                json!({"records":[]}),
                "disconnected",
            ),
            (
                {
                    let mut s = lagging();
                    s["health"]["evidence_error"] = json!("write failed");
                    s
                },
                {
                    let mut e = ahead();
                    e["diagnostics"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"kind":"write_error"}));
                    e
                },
                "gap",
            ),
            (
                {
                    let mut s = lagging();
                    s["health"]["evidence_error"] = json!("write failed");
                    s
                },
                {
                    let mut e = ahead();
                    e["diagnostics"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"kind":"failed_receive","raw_bytes":[255]}));
                    e
                },
                "gap",
            ),
        ] {
            let output = run(
                &request(None, 64),
                |_, _| Ok(envelope.clone()),
                |_| Ok(state.clone()),
                |_| Ok(()),
            )
            .unwrap();
            assert_eq!(output["status"], expected, "{output}");
        }
    }

    #[test]
    fn reconnect_during_a_quiet_wait_retains_received_evidence() {
        let mut req = request(None, 64);
        req.timeout_ms = 1000;
        let mut reads = 0;
        let mut health_reads = 0;
        let output = run(
            &req,
            |_, _| {
                reads += 1;
                Ok(json!({"records":[record(11, b"before reconnect")]}))
            },
            |_| {
                health_reads += 1;
                let mut state = healthy();
                state["health"]["evidence_through_seq"] = json!(11);
                state["health"]["connection_generation"] = json!(health_reads);
                Ok(state)
            },
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(output["status"], "reconnected");
        assert_eq!(
            output["records"][0]["bytes"],
            json!(b"before reconnect".to_vec())
        );
        assert_eq!(reads, 1, "quiet capture should not rescan the journal");
        assert_eq!(health_reads, 2);
    }

    #[test]
    fn status_request_expiring_at_deadline_reports_timeout_and_keeps_bytes() {
        let mut req = request(None, 64);
        req.timeout_ms = 50;
        let mut probes = 0;
        let output = run(
            &req,
            |_, _| Ok(json!({"records":[record(11, b"before deadline")]})),
            |remaining| {
                probes += 1;
                if probes == 1 {
                    return Ok(healthy());
                }
                std::thread::sleep(remaining + Duration::from_millis(5));
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "status request exceeded remaining deadline",
                )
                .into())
            },
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(output["status"], "timeout");
        assert_eq!(
            output["records"][0]["bytes"],
            json!(b"before deadline".to_vec())
        );
    }

    #[test]
    fn expired_deadline_does_not_match_a_late_batch() {
        let mut req = request(Some("done"), 64);
        req.timeout_ms = 1;
        let output = run(
            &req,
            |_, _| {
                std::thread::sleep(Duration::from_millis(5));
                Ok(json!({"records":[record(11, b"done")]}))
            },
            |_| Ok(healthy()),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(output["status"], "timeout");
        assert_eq!(output["through_rx_seq"], 10);
        assert!(output["records"].as_array().unwrap().is_empty());
    }

    #[test]
    fn actual_output_budget_counts_follow_events_and_preserves_cap_continuation() {
        let source: Vec<Value> = (11..211).map(|seq| record(seq, b"x\n")).collect();
        for follow in [false, true] {
            let mut req = request(None, 4096);
            req.max_output_bytes = MIN_OUTPUT_BYTES;
            req.follow = follow;
            let mut emitted = Vec::new();
            let first = run(
                &req,
                |_, _| Ok(json!({"records":source})),
                |_| Ok(healthy()),
                |event| {
                    emitted.push(event.clone());
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(first["status"], "cap");
            let bytes =
                encoded_len(&first) + 1 + emitted.iter().map(|e| encoded_len(e) + 1).sum::<u64>();
            assert!(
                bytes <= req.max_output_bytes,
                "actual output {bytes}: {first}"
            );
            assert_eq!(first["next_record_bytes"], 2);
            assert!(first["required_output_bytes"].as_u64().unwrap() > req.max_output_bytes);
            let cursor = first["through_rx_seq"].as_u64().unwrap();
            assert!(cursor > req.since && cursor < 210);
            assert_eq!(
                first["records"].as_array().unwrap().len(),
                (cursor - req.since) as usize
            );
            assert_eq!(
                emitted.len(),
                if follow {
                    (cursor - req.since) as usize
                } else {
                    0
                }
            );

            req.since = cursor;
            req.max_output_bytes = MAX_OUTPUT_BYTES;
            let remainder = run(&req, |since, _| Ok(json!({"records":source.iter().filter(|r| r["rx_seq"].as_u64().unwrap() > since).collect::<Vec<_>>()})), |_| Ok(healthy()), |_| Ok(())).unwrap();
            assert_eq!(remainder["records"][0]["rx_seq"], cursor + 1);
            assert_eq!(remainder["through_rx_seq"], 210);
            assert_eq!(
                first["records"].as_array().unwrap().len()
                    + remainder["records"].as_array().unwrap().len(),
                source.len()
            );
        }
    }

    #[test]
    fn huge_fault_diagnostics_report_source_lengths_and_explicit_truncation() {
        let mut req = request(None, 4096);
        req.max_output_bytes = MIN_OUTPUT_BYTES;
        let raw_fault = vec![255_u8; 40_000];
        let mut emitted_bytes = 0;
        let output = run(&req, |_, _| Ok(json!({"records":[record(11,b"fault\xff\n")],"diagnostics":[
            {"kind":"malformed_record","message":"bad \"record\" 😀".repeat(20_000),"raw_bytes":raw_fault},
            {"kind":"capture_pending","message":"pending"}
        ]})), |_| Ok(healthy()), |event| { emitted_bytes += encoded_len(event) + 1; Ok(()) }).unwrap();
        assert_eq!(output["status"], "capture_error");
        assert_eq!(
            output["records"][0]["bytes"],
            json!(b"fault\xff\n".to_vec())
        );
        assert_eq!(output["raw_length"], 40_007);
        assert_eq!(output["diagnostics_truncated"], true);
        assert_eq!(output["raw_truncated"], true);
        assert_eq!(output["diagnostics"][0]["raw_length"], 40_000);
        assert_eq!(output["diagnostics"][0]["raw_truncated"], true);
        assert!(encoded_len(&output) + 1 + emitted_bytes <= req.max_output_bytes);
    }

    #[test]
    fn benign_pending_diagnostics_do_not_end_acquisition_or_discard_invalid_utf8() {
        let output = run(&request(Some("done"), 64), |_, _| Ok(json!({"records":[record(11,b"oops\xff\npartial")],"diagnostics":[{"kind":"incomplete_tail","raw_bytes":[255],"raw_length":1}]})), |_| Ok(healthy()), |_| Ok(())).unwrap();
        assert_eq!(output["status"], "timeout");
        assert_eq!(
            output["records"][0]["bytes"],
            json!(b"oops\xff\npartial".to_vec())
        );
        assert_eq!(output["diagnostics"][0]["raw_bytes"], json!([255]));
        assert_eq!(output["raw_truncated"], false);
    }

    #[test]
    fn failure_after_an_accepted_record_retains_its_raw_bytes() {
        let output = run(
            &request(None, 64),
            |_, _| {
                Ok(json!({"records":[record(11,b"fault\xff"),record(12,b"bad")],"diagnostics":[]}))
            },
            |_| Err(anyhow!("unavailable")),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(output["status"], "daemon_unavailable");
        assert_eq!(output["records"][0]["bytes"], json!(b"fault\xff".to_vec()));
        assert_eq!(output["through_rx_seq"], 12);
    }

    fn faulted(pattern: Option<&str>, faults: &[(&str, &str)]) -> Request {
        let mut req = request(pattern, 64);
        req.faults = faults
            .iter()
            .map(|(n, p)| (n.to_string(), p.to_string()))
            .collect();
        req
    }

    fn run_once(req: &Request, records: Vec<Value>) -> Value {
        run(
            req,
            |_, _| Ok(json!({ "records": records })),
            |_| Ok(healthy()),
            |_| Ok(()),
        )
        .unwrap()
    }

    #[test]
    fn fault_rule_ends_the_wait_with_its_name_and_offset() {
        let req = faulted(
            Some("login:"),
            &[("panic", "Kernel panic"), ("oops", "Oops:")],
        );
        let output = run_once(
            &req,
            vec![record(11, b"boot\nKernel panic - not syncing\n")],
        );
        assert_eq!(output["status"], "fault", "{output}");
        assert_eq!(
            output["fault"],
            json!({"name":"panic", "pattern":"Kernel panic", "offset":5})
        );
        assert_eq!(output["fault_rules"], json!(["panic", "oops"]));
        assert_eq!(output["received_bytes"], 32);
    }

    #[test]
    fn earlier_pattern_beats_a_later_fault() {
        let req = faulted(Some("login:"), &[("oops", "Oops:")]);
        let output = run_once(&req, vec![record(11, b"login: then Oops:")]);
        assert_eq!(output["status"], "matched");
        assert!(output["fault"].is_null());
        assert_eq!(output["fault_rules"], json!(["oops"]));
    }

    #[test]
    fn earlier_fault_beats_a_later_pattern() {
        let req = faulted(Some("login:"), &[("oops", "Oops:")]);
        let output = run_once(&req, vec![record(11, b"Oops: then login:")]);
        assert_eq!(output["status"], "fault");
        assert_eq!(output["fault"]["offset"], 0);
    }

    #[test]
    fn a_tie_goes_to_the_pattern_then_to_the_first_fault() {
        let req = faulted(Some("panic"), &[("a", "panic now")]);
        let output = run_once(&req, vec![record(11, b"panic now")]);
        assert_eq!(output["status"], "matched");
        assert!(output["fault"].is_null());

        let req = faulted(None, &[("first", "panic"), ("second", "panic now")]);
        let output = run_once(&req, vec![record(11, b"panic now")]);
        assert_eq!(output["status"], "fault");
        assert_eq!(output["fault"]["name"], "first");
    }

    #[test]
    fn fault_pattern_may_span_two_records() {
        let req = faulted(None, &[("oops", "Oops:")]);
        let output = run_once(&req, vec![record(11, b"xOo"), record(12, b"ps:")]);
        assert_eq!(output["status"], "fault");
        assert_eq!(output["fault"]["offset"], 1);
        assert_eq!(output["through_rx_seq"], 12);
    }

    #[test]
    fn no_rules_reports_an_empty_rule_list_and_null_fault() {
        let output = run_once(&request(Some("done"), 64), vec![record(11, b"nothing")]);
        assert_eq!(output["status"], "timeout");
        assert_eq!(output["fault_rules"], json!([]));
        assert!(output["fault"].is_null());
    }

    #[test]
    fn empty_fault_parts_are_refused() {
        let req = faulted(None, &[("oops", "")]);
        assert!(run(
            &req,
            |_, _| Ok(json!({"records":[]})),
            |_| Ok(healthy()),
            |_| Ok(())
        )
        .is_err());
    }

    #[test]
    fn fault_result_fits_a_tight_output_budget() {
        let long = "x".repeat(1024);
        let mut req = faulted(None, &[("big", long.as_str())]);
        req.max_output_bytes = MIN_OUTPUT_BYTES;
        let output = run_once(&req, vec![record(11, long.as_bytes())]);
        assert!(
            encoded_len(&output) < MIN_OUTPUT_BYTES,
            "{}",
            encoded_len(&output)
        );
    }

    #[test]
    fn measured_result_length_matches_the_encoded_result() {
        let records: [&[u8]; 7] = [
            b"",
            b"boot",
            b"\n",
            b"a\nbc\n\nd",
            &[0, 9, 10, 99, 100, 255],
            b"no newline yet",
            b"\r\nlogin: ",
        ];
        for include_pending in [true, false] {
            for since in [0, 10] {
                let mut req = request(None, MAX_BYTES);
                req.since = since;
                req.include_pending = include_pending;
                let mut acquired = Acquired::new(since);
                let notes = Diagnostics::default();
                let meta = ResultMeta {
                    started_at_ms: 1,
                    finished_at_ms: 2,
                    elapsed_ms: 3,
                    next_record_bytes: None,
                    required_output_bytes: None,
                    fault: None,
                };
                for (i, bytes) in records.iter().enumerate() {
                    let step = acquired.step(&record(since + 1 + i as u64, bytes)).unwrap();
                    let measured = result_len(&req, &acquired, &step, "timeout", &notes, &meta);
                    let lines: u64 = step.lines.iter().map(encoded_len).sum();
                    assert_eq!(step.lines_len, lines);
                    acquired.commit(step);
                    let encoded = encoded_len(&result(&req, &acquired, "timeout", &notes, &meta));
                    assert_eq!(
                        measured, encoded,
                        "record {i}, pending {include_pending}, since {since}"
                    );
                }
                // Only the first line can start before the boundary.
                let unknown: Vec<bool> = acquired
                    .lines
                    .iter()
                    .map(|line| line["prefix_unknown"] == true)
                    .collect();
                assert_eq!(unknown.len(), 6);
                assert_eq!(unknown[0], since > 0);
                assert!(!unknown[1..].contains(&true));
            }
        }
    }

    #[test]
    fn many_one_byte_records_are_acquired_in_linear_time() {
        // A USB serial adapter can deliver a byte per read, so a boot log is
        // tens of thousands of records. Re-encoding everything acquired for
        // each record took 37 s for 8000 of them in a release build.
        let n = 20_000u64;
        let mut req = request(Some("never-matches"), MAX_BYTES);
        req.follow = false;
        let records: Vec<Value> = (0..n)
            .map(|i| {
                record(
                    11 + i,
                    &[if i % 64 == 63 {
                        b'\n'
                    } else {
                        b'a' + (i % 26) as u8
                    }],
                )
            })
            .collect();
        let mut envelope = Some(json!({"records": records}));
        let started = Instant::now();
        let output = run(
            &req,
            |_, _| Ok(envelope.take().unwrap_or_else(|| json!({"records": []}))),
            |_| {
                let mut state = healthy();
                state["health"]["evidence_through_seq"] = json!(10 + n);
                Ok(state)
            },
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(output["received_bytes"], n);
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "took {:?}",
            started.elapsed()
        );
    }
}

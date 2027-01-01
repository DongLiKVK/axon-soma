use axon_protocol::native_wire::{Frame, receive, send};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn now_ms() -> Result<u64, String> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(error)?;
    u64::try_from(elapsed.as_millis()).map_err(error)
}

fn decode(bytes: &[u8]) -> Result<Frame, String> {
    serde_json::from_slice(bytes).map_err(error)
}

fn optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn stable(a: &Frame, b: &Frame) -> bool {
    a.v == b.v
        && a.cap == b.cap
        && a.parent == b.parent
        && a.project == b.project
        && a.task == b.task
        && a.job == b.job
        && a.base == b.base
        && a.model == b.model
        && a.policy == b.policy
        && a.budget == b.budget
        && a.attempt == b.attempt
}

fn recover_request(bytes: &[u8], mut approved: Frame) -> Result<Frame, String> {
    approved.issued = decode(bytes)?.issued;
    let recorded = receive(bytes, "soma", "axon", approved.issued, &approved)?;
    if !stable(&approved, &recorded)
        || recorded.kind != "submit"
        || recorded.seq != approved.seq
        || recorded.used != approved.used
        || recorded.candidate != approved.candidate
        || recorded.decision != approved.decision
        || recorded.issued != approved.issued
    {
        return Err("request does not match approval".into());
    }
    Ok(recorded)
}

fn request(root: &Path, mut approved: Frame) -> Result<Frame, String> {
    let path = root.join("request.json");
    if let Some(bytes) = optional(&path)? {
        return recover_request(&bytes, approved);
    }
    match fs::metadata(root.join("timeline.jsonl")) {
        Ok(meta) if meta.len() != 0 => return Err("timeline exists without request".into()),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(error(e)),
        _ => {}
    }
    let now = now_ms()?;
    approved.issued = now;
    let bytes = send(&approved, "soma", "axon", now)?;
    let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            return recover_request(&fs::read(path).map_err(error)?, approved);
        }
        Err(e) => return Err(error(e)),
    };
    file.write_all(&bytes).map_err(error)?;
    file.sync_all().map_err(error)?;
    Ok(approved)
}

struct Timeline {
    expected: Frame,
    last: u64,
    used: u64,
    finished: Option<String>,
    complete: bool,
}

impl Timeline {
    fn new(request: Frame) -> Self {
        Self {
            last: request.seq,
            used: request.used,
            expected: request,
            finished: None,
            complete: false,
        }
    }

    fn next(&self) -> Result<u64, String> {
        self.last
            .checked_add(1)
            .ok_or_else(|| "sequence exhausted".into())
    }

    fn accept(&mut self, bytes: &[u8], replay: bool) -> Result<(), String> {
        if self.complete {
            return Err("event after receipt".into());
        }
        let sender = if self.finished.is_some() {
            "lydi"
        } else {
            "axon"
        };
        let observed = decode(bytes)?;
        let now = if replay { observed.issued } else { now_ms()? };
        let mut expected = self.expected.clone();
        expected.seq = self.next()?;
        expected.kind = observed.kind;
        expected.issued = observed.issued;
        expected.used = observed.used;
        expected.candidate = observed.candidate;
        expected.decision = observed.decision;
        let event = receive(bytes, sender, "soma", now, &expected)?;
        if !stable(&self.expected, &event)
            || event.seq != expected.seq
            || event.used < self.used
            || event.used > self.expected.budget
        {
            return Err("invalid ticket identity, sequence or usage".into());
        }
        match (self.finished.as_ref(), event.kind.as_str()) {
            (None, "progress") => {}
            (None, "finish") if !event.candidate.is_empty() => {
                self.finished = Some(event.candidate);
            }
            (Some(candidate), "receipt") if candidate == &event.candidate => {
                self.complete = true;
            }
            _ => return Err("invalid event order or candidate".into()),
        }
        self.last = event.seq;
        self.used = event.used;
        Ok(())
    }
}

fn raw_line(bytes: &[u8]) -> Result<&[u8], String> {
    let line = bytes
        .strip_suffix(b"\r\n")
        .or_else(|| bytes.strip_suffix(b"\n"))
        .unwrap_or(bytes);
    if line.is_empty() || line.contains(&b'\n') || line.contains(&b'\r') {
        return Err("expected one raw JSON line".into());
    }
    Ok(line)
}

fn replay(file: &File, state: &mut Timeline) -> Result<(), String> {
    let mut reader = BufReader::new(file);
    let mut bytes = Vec::new();
    while reader.read_until(b'\n', &mut bytes).map_err(error)? != 0 {
        if !bytes.ends_with(b"\n") {
            return Err("incomplete timeline record".into());
        }
        state.accept(raw_line(&bytes)?, true)?;
        bytes.clear();
    }
    Ok(())
}

pub fn run(root: &Path, session: &str) -> Result<(), String> {
    // Keep the lock handle alive through replay and delivery, not on approved.json.
    let listener = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(".listener.lock"))
        .map_err(error)?;
    listener.try_lock().map_err(error)?;
    let approval = File::open(root.join("approved.json")).map_err(error)?;
    let approved: Frame = serde_json::from_reader(BufReader::new(approval)).map_err(error)?;
    if approved.parent != session
        || approved.project != "Soma"
        || approved.kind != "submit"
        || approved.policy != "roles-zh-v2"
        || approved.attempt != 1
        || approved.budget > 32_000
        || approved.seq != 1
        || approved.used > approved.budget
    {
        return Err("invalid submission approval".into());
    }
    let mut state = Timeline::new(request(root, approved)?);
    let mut log = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(root.join("timeline.jsonl"))
        .map_err(error)?;
    replay(&log, &mut state)?;

    let deadline = Instant::now() + Duration::from_secs(300);
    while !state.complete {
        let path = root.join(format!("{}.json", state.next()?));
        let bytes = loop {
            if Instant::now() >= deadline {
                return Err("timed out waiting for ticket events".into());
            }
            if let Some(bytes) = optional(&path)? {
                break bytes;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.min(Duration::from_millis(100)));
        };
        let mut line = raw_line(&bytes)?.to_vec();
        state.accept(&line, false)?;
        line.push(b'\n');
        log.write_all(&line).map_err(error)?;
        log.sync_data().map_err(error)?;
        let mut stdout = io::stdout().lock();
        stdout.write_all(&line).map_err(error)?;
        stdout.flush().map_err(error)?;
    }
    Ok(())
}

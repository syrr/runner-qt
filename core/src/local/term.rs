//! One runnerd pipe per interactive client. No Qt singleton, presence or polling.
use super::*;
use std::sync::mpsc::{self, SyncSender};

const TIMEOUT: Duration = Duration::from_secs(35);

pub use super::LOCAL_HOST;

pub trait Screen: Write {
    fn restore(&mut self, snapshot: &[u8]) -> io::Result<()>;
}
enum Message {
    Wire(Frame),
    Keys(Vec<u8>),
}

pub enum Launch {
    Shell,
    Agent(String),
    Resume(String),
}
pub struct Client {
    pipe: Stream,
    tx: SyncSender<io::Result<Message>>,
    rx: Receiver<io::Result<Message>>,
    id: u64,
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.to_owned())
}

impl Client {
    pub fn connect() -> io::Result<Self> {
        let pipe = connect_stream().map_err(|e| io::Error::new(e.kind(), format!("runnerd: {e}")))?;
        let mut reader = pipe.try_clone()?;
        let (tx, rx) = mpsc::sync_channel(32);
        let sender = tx.clone();
        std::thread::spawn(move || loop {
            let msg = Frame::read(&mut reader).map(Message::Wire);
            let end = msg.is_err();
            if sender.send(msg).is_err() || end {
                break;
            }
        });
        let mut client = Self { pipe, tx, rx, id: 0 };
        client.send(Frame::json(HELLO, &json!({"exe_sha256":"", "client":"runner-term"})))?;
        match client.receive(Duration::from_secs(5))? {
            Message::Wire(Frame { kind: WELCOME, .. }) => Ok(client),
            _ => Err(invalid("runnerd handshake failed; check Runner version")),
        }
    }

    fn send(&mut self, frame: Frame) -> io::Result<()> {
        self.pipe.write_all(&frame.encode()?)
    }

    fn receive(&self, wait: Duration) -> io::Result<Message> {
        self.rx
            .recv_timeout(wait)
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "runnerd timeout"))?
    }

    fn request(&mut self, name: &str, args: Value) -> io::Result<Value> {
        self.id += 1;
        self.send(Frame::json(REQUEST, &json!({"id":self.id,"request":{(name):args}})))?;
        let start = Instant::now();
        loop {
            let wait = TIMEOUT.checked_sub(start.elapsed()).ok_or(io::ErrorKind::TimedOut)?;
            let Message::Wire(frame) = self.receive(wait)? else { continue };
            if !matches!(frame.kind, RESPONSE | REQUEST_ERROR) {
                continue;
            }
            let mut reply = frame.decode_json().ok_or_else(|| invalid("invalid runnerd response"))?;
            if reply["id"] != self.id {
                continue;
            }
            if frame.kind == REQUEST_ERROR {
                return Err(io::Error::other(
                    reply["message"].as_str().unwrap_or("request rejected").to_owned(),
                ));
            }
            let result = reply
                .get_mut("response")
                .and_then(|r| r.get_mut(name))
                .ok_or_else(|| invalid("unexpected runnerd response"))?;
            if let Some(err) = result.get("Err") {
                return Err(io::Error::other(
                    err["message"]
                        .as_str()
                        .or_else(|| err.as_str())
                        .unwrap_or("runnerd request failed")
                        .to_owned(),
                ));
            }
            return result
                .get_mut("Ok")
                .map(Value::take)
                .ok_or_else(|| invalid("missing runnerd result"));
        }
    }

    pub fn computers(&mut self) -> io::Result<Value> {
        self.request("remote_computers", json!({}))
    }

    pub fn overview(&mut self, computer: &str) -> io::Result<Value> {
        if computer != LOCAL_HOST {
            return self.request("remote_overview", json!({"computer":computer}));
        }
        let mut result =
            self.request("session_list_scoped_v2", json!({"caller":{"kind":"operator"},"filter":{}}))?;
        if let Some(err) = result.get("Err") {
            return Err(io::Error::other(
                err["message"].as_str().unwrap_or("local list failed").to_owned(),
            ));
        }
        let entries = result["Ok"].as_array_mut().ok_or_else(|| invalid("invalid local session list"))?;
        let mut sessions = serde_json::Map::new();
        for entry in entries {
            let id = entry["session_id"]
                .as_str()
                .ok_or_else(|| invalid("missing local session id"))?
                .to_owned();
            if entry["status"] == "running" && entry["activity"].is_string() {
                entry["status"] = entry["activity"].take();
            }
            sessions.insert(id, entry.take());
        }
        Ok(json!({"sessions":sessions}))
    }

    pub fn start(
        &mut self,
        computer: &str,
        launch: Launch,
        cwd: Option<&str>,
        (cols, rows): (u16, u16),
    ) -> io::Result<String> {
        if computer == LOCAL_HOST {
            let reply = match launch {
                Launch::Shell => self.request(
                    "session_start_shell_in",
                    json!({
                        "scope":"Infer","cwd":cwd,"worktree":null,"cols":cols,"rows":rows
                    }),
                )?,
                Launch::Agent(runtime) => self.request(
                    "session_start_chat",
                    json!({
                        "args":{"runtime":runtime,"cwd":cwd,"cols":cols,"rows":rows}
                    }),
                )?,
                Launch::Resume(id) => self.request(
                    "session_resume",
                    json!({
                        "session_id":id,"cols":cols,"rows":rows,"restore_in_main":null
                    }),
                )?,
            };
            return reply["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| invalid("missing local session id"));
        }
        let mut action = match launch {
            Launch::Shell => json!({"type":"startShell"}),
            Launch::Agent(runtime) => json!({"type":"startChat","runtime":runtime}),
            Launch::Resume(session) => json!({"type":"resume","session":session}),
        };
        if let Some(path) = cwd {
            action["cwd"] = json!(path);
        }
        action["id"] = json!(self.id + 1);
        action["cols"] = json!(cols);
        action["rows"] = json!(rows);
        let reply = self.request("remote_request", json!({"computer":computer,"request":action}))?;
        reply["result"]["session"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| invalid("missing session id"))
    }

    fn input(&mut self, prefix: &[u8], bytes: &[u8]) -> io::Result<()> {
        let payload = [prefix, bytes].concat();
        self.send(Frame { kind: INPUT, payload })
    }

    pub fn stream(
        mut self,
        computer: &str,
        session: &str,
        input: impl Read + Send + 'static,
        mut output: impl Screen,
        size: impl Fn() -> io::Result<(u16, u16)>,
    ) -> io::Result<()> {
        let local = computer == LOCAL_HOST;
        if computer.is_empty()
            || computer.contains(':')
            || session.is_empty()
            || (local && session.starts_with("remote:"))
        {
            return Err(invalid("invalid terminal address"));
        }
        let address = if local { session.to_owned() } else { format!("remote:{computer}:{session}") };
        let prefix = session_payload(&address)?;
        let mut input = Some(input);
        let mut pending = Vec::new();
        let mut grid = size()?;
        if local {
            self.request(
                "terminal_take_back",
                json!({
                    "session_id":session,"cols":grid.0,"rows":grid.1,"cell_width":9,"cell_height":18
                }),
            )?;
        }
        'attach: loop {
            self.id += 1;
            let mut attach = numbered(ATTACH, self.id);
            attach.payload.extend(&prefix);
            if !local {
                attach.payload.extend(serde_json::to_vec(&json!({
                    "computer":computer, "session":session, "cols":grid.0, "rows":grid.1,
                    "take_control":true, "passive":false
                }))?);
            }
            self.send(attach)?;
            let mut subscriber = None;
            let mut snapshot_seq = 0;
            let mut binary = None;
            let mut ready = false;
            let started = Instant::now();
            let mut last_check = Instant::now();
            loop {
                if !ready && started.elapsed() > TIMEOUT {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "terminal attach timeout"));
                }
                if ready && last_check.elapsed() >= Duration::from_millis(100) {
                    last_check = Instant::now();
                    let next = size()?;
                    if grid != next {
                        grid = next;
                        let mut payload = prefix.clone();
                        payload.extend(subscriber.unwrap_or(0u64).to_le_bytes());
                        let cell = if local { [9, 18] } else { [0, 0] };
                        for n in [grid.0, grid.1, cell[0], cell[1]] {
                            payload.extend(n.to_le_bytes());
                        }
                        self.send(Frame { kind: RESIZE, payload })?;
                    }
                }
                let msg = match self.rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(msg) => msg?,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(_) => return Err(io::ErrorKind::BrokenPipe.into()),
                };
                let frame = match msg {
                    Message::Wire(frame) => frame,
                    Message::Keys(bytes) => {
                        if bytes.is_empty() {
                            return self.send(numbered(DETACH, self.id));
                        }
                        if ready {
                            self.input(&prefix, &bytes)?;
                        } else if pending.len() + bytes.len() <= TERMINAL_CHUNK {
                            pending.extend(bytes);
                        } else {
                            return Err(io::Error::other("input buffer full during resync"));
                        }
                        continue;
                    }
                };
                if frame.kind == EVENT {
                    if let Some(ev) = frame.decode_json() {
                        let event = &ev["event"];
                        let payload = &event["payload"];
                        if event["name"] == "session/input-error" && payload["session_id"] == address {
                            return Err(io::Error::other(
                                payload["message"].as_str().unwrap_or("input rejected").to_owned(),
                            ));
                        }
                    }
                    continue;
                }
                if !matches!(
                    frame.kind,
                    SNAPSHOT
                        | SNAPSHOT_DATA
                        | OUTPUT
                        | RESYNC
                        | TERMINAL_CLOSED
                        | ATTACH_ERROR
                        | SNAPSHOT_ERROR
                ) {
                    continue;
                }
                let mut bin = Binary(&frame.payload);
                if bin.u64()? != self.id {
                    continue;
                }
                match frame.kind {
                    SNAPSHOT => {
                        let (id, ghostty, seq) = snapshot_header(bin)?;
                        snapshot_seq = seq;
                        if ghostty && !local {
                            return Err(invalid("unexpected remote binary snapshot"));
                        }
                        subscriber = Some(id);
                        binary = ghostty.then(Vec::new);
                        output.write_all(b"\x1b[0m\x1b[2J\x1b[H")?;
                    }
                    SNAPSHOT_DATA => {
                        if subscriber.is_none() || ready {
                            return Err(invalid("unexpected snapshot chunk"));
                        }
                        let last = bin.u8()? != 0;
                        if let Some(buf) = &mut binary {
                            if buf.len() + bin.0.len() > 256 * 1024 * 1024 {
                                return Err(invalid("local snapshot exceeds 256 MiB"));
                            }
                            buf.extend_from_slice(bin.0);
                        } else {
                            output.write_all(bin.0)?;
                        }
                        if last {
                            if let Some(buf) = binary.take() {
                                output.restore(&buf)?;
                            }
                            output.flush()?;
                            ready = true;
                            for chunk in pending.chunks(8192) {
                                self.input(&prefix, chunk)?;
                            }
                            pending.clear();
                            if let Some(reader) = input.take() {
                                read_keys(reader, self.tx.clone());
                            }
                        }
                    }
                    OUTPUT => {
                        if !ready {
                            return Err(invalid("output before snapshot"));
                        }
                        // Output already contained in the snapshot was produced
                        // while nobody was attached (program startup replies).
                        if bin.u64()? <= snapshot_seq {
                            continue;
                        }
                        bin.u8()?;
                        output.write_all(bin.0)?;
                        output.flush()?;
                    }
                    RESYNC => {
                        self.send(numbered(DETACH, self.id))?;
                        continue 'attach;
                    }
                    TERMINAL_CLOSED => return Ok(()),
                    _ => return Err(io::Error::other(String::from_utf8_lossy(bin.0).into_owned())),
                }
            }
        }
    }

    /// A freshly started program probes the terminal (DA / cursor reports)
    /// while it initialises. Taking the size over during that window makes the
    /// late reply land as typed input, so give it a head start: at least
    /// `min`, and longer only until the session reports a live process.
    pub fn settle(&mut self, computer: &str, session: &str, min: Duration) -> io::Result<()> {
        let start = Instant::now();
        loop {
            // A failed list request is not a reason to block: keep waiting.
            let live = self.overview(computer).ok().map(|o| {
                let s = &o["sessions"][session];
                s.is_null()
                    || s["activity"].as_str().is_some()
                    || s["status"].as_str().is_some_and(|s| s == "idle" || s == "working")
            });
            match live {
                Some(true) if start.elapsed() >= min => return Ok(()),
                _ => (),
            }
            if start.elapsed() >= Duration::from_secs(6) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(120));
        }
    }
}

fn snapshot_header(mut bin: Binary<'_>) -> io::Result<(u64, bool, u64)> {
    let subscriber = bin.u64()?;
    let seq = bin.u64()?;
    match bin.u8()? {
        0 => (),
        1 => {
            bin.take(32)?;
        }
        _ => return Err(invalid("invalid snapshot activity")),
    }
    let binary = match bin.u8()? {
        0 => false,
        1 => true,
        _ => return Err(invalid("terminal snapshot unavailable or unsupported")),
    };
    bin.take(20)?;
    Ok((subscriber, binary, seq))
}

fn read_keys(mut reader: impl Read + Send + 'static, tx: SyncSender<io::Result<Message>>) {
    std::thread::spawn(move || {
        let mut buf = [0; 8192];
        loop {
            let n = match reader.read(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let _ = tx.send(Err(e));
                    break;
                }
            };
            let end = buf[..n].iter().position(|&b| b == 0x1d).unwrap_or(n);
            if end > 0 && tx.send(Ok(Message::Keys(buf[..end].to_vec()))).is_err() {
                break;
            }
            if end < n || n == 0 {
                let _ = tx.send(Ok(Message::Keys(Vec::new())));
                break;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_header_checks_format_and_truncation() {
        let mut bytes = 123u64.to_le_bytes().to_vec();
        let mut bytes = 123u64.to_le_bytes().to_vec();
        bytes.extend(77u64.to_le_bytes());
        bytes.extend([0; 30]);
        assert_eq!(snapshot_header(Binary(&bytes)).unwrap(), (123, false, 77));
        assert!(snapshot_header(Binary(&bytes[..37])).is_err());
        bytes[17] = 1;
        assert_eq!(snapshot_header(Binary(&bytes)).unwrap(), (123, true, 77));
        for tag in [2, 128, 129] {
            bytes[17] = tag;
            assert!(snapshot_header(Binary(&bytes)).is_err());
        }
        bytes[17] = 0;
        bytes[16] = 1;
        bytes.extend([0; 32]);
        assert_eq!(snapshot_header(Binary(&bytes)).unwrap(), (123, false, 77));
    }

    #[test]
    fn ctrl_c_is_input_but_ctrl_bracket_detaches() {
        let (tx, rx) = mpsc::sync_channel(2);
        read_keys(&b"a\x03\x1dnot input"[..], tx);
        let Message::Keys(first) = rx.recv().unwrap().unwrap() else { panic!() };
        assert_eq!(first, b"a\x03");
        let Message::Keys(last) = rx.recv().unwrap().unwrap() else { panic!() };
        assert!(last.is_empty());
        assert!(rx.recv().is_err());
    }
}

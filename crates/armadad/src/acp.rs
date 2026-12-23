//! The client for `agy acp`, Antigravity's Agent Client Protocol server: JSON-RPC, one message
//! per line. One process serves every thread. It starts when a turn first needs it, and again
//! after it stopped; sessions it had open are then resumed. See plans/ANTIGRAVITY.md.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use nanocode_sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use nanocode_sync::{OnceCell, oneshot};
use serde_json::{Value, json};

/// The mode every session runs in: edits and safe commands go ahead, and `agy` asks about the
/// rest.
const MODE: &str = "auto";
/// How many of the last lines `agy` logs are kept, to say why it stopped.
const LOG_LINES: usize = 50;
/// How long `agy` gets to exit by itself on shutdown.
const EXIT_GRACE: Duration = Duration::from_secs(5);

/// Why a request to `agy` failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AcpError {
    /// `agy`'s own answer.
    Refused { code: i64, message: String },
    /// `agy` can't be started, or stopped before it answered.
    Stopped(String),
}

impl fmt::Display for AcpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused { code: -32000, .. } => f.write_str(
                "Antigravity sign-in required: run `agy login` in a terminal, then retry.",
            ),
            Self::Refused { message, .. } => write!(f, "Antigravity: {message}"),
            Self::Stopped(reason) => f.write_str(reason),
        }
    }
}

/// What `agy` sends about a session while a turn listens to it.
#[derive(Debug)]
pub(crate) enum Incoming {
    /// A `session/update`'s `update`.
    Update(Value),
    /// A `session/request_permission`'s `params`, to answer with [`Acp::respond`] under `id`.
    Permission { id: Value, request: Value },
    /// The answer to the [`Acp::prompt`] that returned `prompt`.
    Answer { prompt: u64, reply: Reply },
}

type Reply = Result<Value, AcpError>;
type Slot = Arc<Mutex<Option<Process>>>;

/// A handle on the `agy acp` process, shared by every thread.
#[derive(Clone)]
pub(crate) struct Acp {
    command: Arc<dyn Fn() -> Command + Send + Sync>,
    process: Slot,
}

/// A running `agy acp`. Dropping it closes its stdin, which ends it.
struct Process {
    /// Tells it from the one before it.
    id: u32,
    child: Arc<Mutex<Child>>,
    out: mpsc::Sender<Value>,
    /// Set once `initialize` was answered.
    ready: Arc<OnceCell<()>>,
    next_id: u64,
    pending: HashMap<u64, Asker>,
    /// The sessions this process has open.
    sessions: HashMap<String, Session>,
}

/// Who waits for the answer to a request.
enum Asker {
    Call(oneshot::Sender<Reply>),
    /// A turn, which gets it among the session's updates: in the order `agy` sent them.
    Turn(UnboundedSender<Incoming>),
}

impl Asker {
    fn answer(self, id: u64, reply: Reply) {
        match self {
            Self::Call(asker) => drop(asker.send(reply)),
            Self::Turn(listener) => drop(listener.send(Incoming::Answer { prompt: id, reply })),
        }
    }
}

#[derive(Default)]
struct Session {
    options: Options,
    /// The running turn, if any.
    listener: Option<UnboundedSender<Incoming>>,
}

/// A session's settings, as `agy` last reported them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Options {
    mode: String,
    model: String,
    effort: String,
    /// The efforts the model takes: none for one without a choice.
    efforts: Vec<String>,
}

impl Options {
    /// Reads the `configOptions` every reply about a session's settings has.
    fn read(reply: &Value) -> Option<Self> {
        let options = reply.get("configOptions")?.as_array()?;
        let option = |id: &str| {
            let of = |o: &&Value| o.get("id").and_then(Value::as_str) == Some(id);
            options.iter().find(of)
        };
        let current = |id: &str| {
            option(id)
                .and_then(|o| o.get("currentValue")?.as_str())
                .unwrap_or_default()
                .to_owned()
        };
        let efforts = option("thought_level")
            .and_then(|o| o.get("options")?.as_array())
            .into_iter()
            .flatten()
            .filter_map(|o| Some(o.get("value")?.as_str()?.to_owned()))
            .collect();
        Some(Self {
            mode: current("mode"),
            model: current("model"),
            effort: current("thought_level"),
            efforts,
        })
    }
}

impl Process {
    /// Sends a request, whose answer goes to `asker`, and returns its number.
    fn send(&mut self, method: &str, params: Value, asker: Asker) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.pending.insert(id, asker);
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        // A closed pipe also ends the reader, which fails what's pending.
        let _ = self.out.send(request);
        id
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A rejection of permission request `request`.
pub(crate) fn declined(request: &Value) -> Value {
    answered(request, "reject_once")
}

/// The answer to a permission request whose turn was told to stop.
pub(crate) fn withdrawn() -> Value {
    json!({"outcome": {"outcome": "cancelled"}})
}

/// Permission for what `request` asks, this once.
pub(crate) fn allowed(request: &Value) -> Value {
    answered(request, "allow_once")
}

/// The answer that picks `request`'s option of `kind`.
fn answered(request: &Value, kind: &str) -> Value {
    let option = request
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|o| o.get("kind").and_then(Value::as_str) == Some(kind))
        .and_then(|o| o.get("optionId"));
    match option {
        Some(option) => json!({"outcome": {"outcome": "selected", "optionId": option}}),
        None => withdrawn(),
    }
}

impl Acp {
    /// A client for the server `command` runs, which starts once it's needed.
    pub(crate) fn new(command: impl Fn() -> Command + Send + Sync + 'static) -> Self {
        Self {
            command: Arc::new(command),
            process: Slot::default(),
        }
    }

    /// Opens a session with `params`: a new one, or `session`, resumed if this process doesn't
    /// have it open. Returns its id.
    pub(crate) async fn open(
        &self,
        session: Option<&str>,
        mut params: Value,
    ) -> Result<String, AcpError> {
        let known = |id: &&str| {
            let process = lock(&self.process);
            let sessions = process.as_ref().map(|p| &p.sessions);
            sessions.is_some_and(|sessions| sessions.contains_key(*id))
        };
        if let Some(id) = session.filter(known) {
            return Ok(id.to_owned());
        }
        let method = match session {
            Some(id) => {
                params["sessionId"] = id.into();
                "session/resume"
            }
            None => "session/new",
        };
        let reply = self.request(method, params).await?;
        self.opened(&reply, session)
    }

    /// Forks session `id`, right after the turn that ends with message `after`, or as it is
    /// now, into a new one opened with `params`. Returns the new one's id.
    pub(crate) async fn fork(
        &self,
        id: &str,
        after: Option<&str>,
        mut params: Value,
    ) -> Result<String, AcpError> {
        params["sessionId"] = id.into();
        if let Some(after) = after {
            // Written any other way, `agy` ignores it and forks everything.
            params["_meta"]["jetbrains"] = json!({"air": {"fork": {"messageId": after}}});
        }
        let reply = self.request("session/fork", params).await?;
        self.opened(&reply, None)
    }

    /// Takes in the session that `reply` says is open now: `session`, unless it says which.
    fn opened(&self, reply: &Value, session: Option<&str>) -> Result<String, AcpError> {
        let id = reply
            .get("sessionId")
            .and_then(Value::as_str)
            .or(session)
            .ok_or_else(|| AcpError::Stopped("Antigravity opened a session without an id".into()))?
            .to_owned();
        if let Some(process) = lock(&self.process).as_mut() {
            let options = Options::read(reply).unwrap_or_default();
            process.sessions.entry(id.clone()).or_default().options = options;
        }
        Ok(id)
    }

    /// Whether session `id` is gone from `agy`'s history, going by its own list: it fails to
    /// resume one it can't find like one it just can't read. When it can't tell, it isn't.
    pub(crate) async fn is_gone(&self, id: &str) -> bool {
        let mut params = json!({});
        loop {
            let Ok(page) = self.request("session/list", params).await else {
                return false;
            };
            let Some(sessions) = page.get("sessions").and_then(Value::as_array) else {
                return false;
            };
            let of = |s: &Value| s.get("sessionId").and_then(Value::as_str) == Some(id);
            if sessions.iter().any(of) {
                return false;
            }
            match page.get("nextCursor").and_then(Value::as_str) {
                Some(cursor) => params = json!({"cursor": cursor}),
                None => return true,
            }
        }
    }

    /// Gives open session `id` Armada's mode, and the model and effort a turn asks for. A
    /// resumed session forgot all three, and an effort carries over to the next model, so the
    /// effort comes last.
    pub(crate) async fn configure(
        &self,
        id: &str,
        model: &str,
        effort: &str,
    ) -> Result<(), AcpError> {
        let mut now = self.options(id)?;
        if now.mode != MODE {
            now = self.set_option(id, "mode", MODE).await?;
        }
        if now.model != model {
            now = self.set_option(id, "model", model).await?;
        }
        if now.effort != effort && now.efforts.iter().any(|e| e == effort) {
            self.set_option(id, "thought_level", effort).await?;
        }
        Ok(())
    }

    fn options(&self, id: &str) -> Result<Options, AcpError> {
        let process = lock(&self.process);
        let session = process.as_ref().and_then(|p| p.sessions.get(id));
        session
            .map(|s| s.options.clone())
            .ok_or_else(|| AcpError::Stopped("Antigravity's session closed".into()))
    }

    async fn set_option(&self, id: &str, option: &str, value: &str) -> Result<Options, AcpError> {
        let params = json!({"sessionId": id, "configId": option, "value": value});
        let reply = self.request("session/set_config_option", params).await?;
        let options = Options::read(&reply).unwrap_or_default();
        if let Some(process) = lock(&self.process).as_mut()
            && let Some(session) = process.sessions.get_mut(id)
        {
            session.options = options.clone();
        }
        Ok(options)
    }

    /// What `agy` sends about open session `id` from now on, until the receiver is dropped.
    pub(crate) fn listen(&self, id: &str) -> UnboundedReceiver<Incoming> {
        let (tx, rx) = unbounded_channel();
        if let Some(process) = lock(&self.process).as_mut()
            && let Some(session) = process.sessions.get_mut(id)
        {
            session.listener = Some(tx);
        }
        rx
    }

    /// Prompts session `id` with content blocks `prompt`. The turn's end answers, which reaches
    /// the session's listener after everything the turn sent, under the number this returns.
    /// Prompted during a turn, `agy` answers one of the two at once, and the turn's end the
    /// other.
    pub(crate) fn prompt(&self, id: &str, prompt: Value) -> Result<u64, AcpError> {
        let mut slot = lock(&self.process);
        let process = slot.as_mut().ok_or_else(stopped)?;
        let session = process.sessions.get(id);
        let listener = session.and_then(|session| session.listener.clone());
        let asker = Asker::Turn(listener.ok_or_else(stopped)?);
        let params = json!({"sessionId": id, "prompt": prompt});
        Ok(process.send("session/prompt", params, asker))
    }

    /// Stops session `id`'s running turn, whose prompt is then answered.
    pub(crate) fn cancel(&self, id: &str) {
        self.write(json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {"sessionId": id},
        }));
    }

    /// Answers request `id` of `agy`'s.
    pub(crate) fn respond(&self, id: &Value, result: Value) {
        self.write(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    /// Closes session `id`, with any turn it runs. The conversation stays in `agy`'s history.
    pub(crate) fn close(&self, id: &str) {
        let open = lock(&self.process)
            .as_mut()
            .is_some_and(|process| process.sessions.remove(id).is_some());
        if open {
            // Nothing waits for the answer.
            let _ = self.call("session/close", json!({"sessionId": id}));
        }
    }

    /// Ends the process, waiting a moment for it to save its conversations.
    pub(crate) fn shut_down(&self) {
        // Dropping it closes its stdin.
        let Some(child) = lock(&self.process).take().map(|p| Arc::clone(&p.child)) else {
            return;
        };
        let deadline = Instant::now() + EXIT_GRACE;
        while Instant::now() < deadline {
            if !matches!(lock(&child).try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        eprintln!("armadad: agy didn't exit in time: ending it");
        let _ = lock(&child).kill();
    }

    /// Sends a request, starting `agy` if it isn't running, and waits for the answer.
    async fn request(&self, method: &str, params: Value) -> Reply {
        let ready = {
            let mut slot = lock(&self.process);
            if slot.is_none() {
                *slot = Some(self.start()?);
            }
            slot.as_ref().map(|p| Arc::clone(&p.ready))
        };
        if let Some(ready) = ready {
            ready
                .get_or_try_init(|| async {
                    let hello = json!({
                        "protocolVersion": 1,
                        "clientCapabilities": {
                            "fs": {"readTextFile": false, "writeTextFile": false},
                            "terminal": false,
                        },
                        "clientInfo": {"name": "armadad", "version": env!("CARGO_PKG_VERSION")},
                    });
                    answer(self.call("initialize", hello)?).await.map(drop)
                })
                .await?;
        }
        answer(self.call(method, params)?).await
    }

    /// Sends a request to the running process.
    fn call(&self, method: &str, params: Value) -> Result<oneshot::Receiver<Reply>, AcpError> {
        let mut slot = lock(&self.process);
        let process = slot.as_mut().ok_or_else(stopped)?;
        let (tx, rx) = oneshot::channel();
        process.send(method, params, Asker::Call(tx));
        Ok(rx)
    }

    fn write(&self, message: Value) {
        if let Some(process) = lock(&self.process).as_ref() {
            let _ = process.out.send(message);
        }
    }

    fn start(&self) -> Result<Process, AcpError> {
        let mut command = (self.command)();
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Ctrl-C reaches a terminal's whole foreground group. In its own, `agy` lives on until
        // armadad has stopped its turns.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command
            .spawn()
            .map_err(|err| AcpError::Stopped(not_started(&err)))?;
        let id = child.id();
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(stopped());
        };
        let child = Arc::new(Mutex::new(child));
        let (out, messages) = mpsc::channel();
        std::thread::spawn(move || write_messages(stdin, &messages));
        let log = Arc::new(Mutex::new(VecDeque::new()));
        let logged = Arc::clone(&log);
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let mut log = lock(&logged);
                if log.len() == LOG_LINES {
                    log.pop_front();
                }
                log.push_back(line);
            }
        });
        let (slot, exited) = (Arc::clone(&self.process), Arc::clone(&child));
        std::thread::spawn(move || {
            // Lines that aren't messages are skipped.
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(message) = serde_json::from_str(&line) {
                    receive(&slot, id, message);
                }
            }
            let gone = lock(&slot).take_if(|process| process.id == id);
            if let Some(process) = gone {
                let error = AcpError::Stopped(why_stopped(&lock(&log)));
                for (id, asker) in process.pending {
                    asker.answer(id, Err(error.clone()));
                }
            }
            // Reaps it.
            let _ = lock(&exited).wait();
        });
        Ok(Process {
            id,
            child,
            out,
            ready: Arc::default(),
            next_id: 1,
            pending: HashMap::new(),
            sessions: HashMap::new(),
        })
    }
}

async fn answer(reply: oneshot::Receiver<Reply>) -> Reply {
    reply.await.unwrap_or_else(|_| Err(stopped()))
}

pub(crate) fn stopped() -> AcpError {
    AcpError::Stopped("Antigravity (`agy`) stopped".to_owned())
}

/// Why `agy` didn't start.
pub(crate) fn not_started(err: &std::io::Error) -> String {
    if err.kind() == std::io::ErrorKind::NotFound {
        "Antigravity isn't installed: armadad can't find `agy` (set ARMADA_AGY_BIN to its path)"
            .to_owned()
    } else {
        format!("Could not start Antigravity (`agy`): {err}")
    }
}

/// Says `agy` stopped by itself, with the last it logged.
fn why_stopped(log: &VecDeque<String>) -> String {
    let last: Vec<&str> = log
        .iter()
        .rev()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .take(3)
        .collect();
    let mut text = "Antigravity (`agy`) stopped unexpectedly".to_owned();
    for (n, line) in last.iter().rev().enumerate() {
        text.push_str(if n == 0 { ": " } else { "\n" });
        text.push_str(line);
    }
    text
}

fn write_messages(mut stdin: ChildStdin, messages: &mpsc::Receiver<Value>) {
    for message in messages {
        let sent = writeln!(stdin, "{message}").and_then(|()| stdin.flush());
        if sent.is_err() {
            return;
        }
    }
}

/// Hands a message from process `id` to whom it's for.
fn receive(slot: &Slot, id: u32, mut message: Value) {
    let mut slot = lock(slot);
    let Some(process) = slot.as_mut().filter(|process| process.id == id) else {
        return;
    };
    let request = message.get("id").filter(|id| !id.is_null()).cloned();
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        let asked = request
            .and_then(|id| id.as_u64())
            .and_then(|id| Some((id, process.pending.remove(&id)?)));
        if let Some((id, asker)) = asked {
            asker.answer(id, read_reply(message));
        }
        return;
    };
    let method = method.to_owned();
    let mut params = message
        .get_mut("params")
        .map(Value::take)
        .unwrap_or_default();
    let listener = params
        .get("sessionId")
        .and_then(Value::as_str)
        .and_then(|session| process.sessions.get(session)?.listener.as_ref());
    match (method.as_str(), request) {
        ("session/update", None) => {
            if let (Some(listener), Some(update)) = (listener, params.get_mut("update")) {
                let _ = listener.send(Incoming::Update(update.take()));
            }
        }
        ("session/request_permission", Some(id)) => {
            let answer = declined(&params);
            let taken = listener.is_some_and(|listener| {
                let request = params;
                let id = id.clone();
                listener.send(Incoming::Permission { id, request }).is_ok()
            });
            // No turn to ask on behalf of: `agy` would wait for an answer forever.
            if !taken {
                let _ = process
                    .out
                    .send(json!({"jsonrpc": "2.0", "id": id, "result": answer}));
            }
        }
        (_, Some(id)) => {
            let error = json!({"code": -32601, "message": "Method not found"});
            let _ = process
                .out
                .send(json!({"jsonrpc": "2.0", "id": id, "error": error}));
        }
        (_, None) => {}
    }
}

fn read_reply(mut message: Value) -> Reply {
    let Some(error) = message.get("error") else {
        return Ok(message
            .get_mut("result")
            .map(Value::take)
            .unwrap_or_default());
    };
    let text = error.get("message").and_then(Value::as_str);
    Err(AcpError::Refused {
        code: error
            .get("code")
            .and_then(Value::as_i64)
            .unwrap_or_default(),
        message: text.unwrap_or("the request failed").to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_agy;

    #[test]
    fn a_session_gets_the_mode_then_the_model_then_the_effort() {
        let exec = nanocode_executor::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let acp = mock_agy::acp(&["config"]);
        exec.block_on(async {
            let params = json!({"cwd": "/work/kettle", "mcpServers": []});
            let id = acp.open(None, params.clone()).await.unwrap();
            let again = acp.open(Some(&id), params).await.unwrap();
            assert_eq!(again, id, "open already");
            let settings = |acp: &Acp| {
                let now = acp.options(&id).unwrap();
                [now.mode, now.model, now.effort]
            };
            assert_eq!(settings(&acp), ["default", "gemini-4-neon", "high"]);
            acp.configure(&id, "claude-opus-5-5", "low").await.unwrap();
            assert_eq!(settings(&acp), [MODE, "claude-opus-5-5", "low"]);
            // An effort the model doesn't have is left alone.
            acp.configure(&id, "claude-opus-5-5", "max").await.unwrap();
            assert_eq!(settings(&acp), [MODE, "claude-opus-5-5", "low"]);
            acp.close(&id);
            assert!(acp.options(&id).is_err());
        });
        acp.shut_down();
        assert!(lock(&acp.process).is_none());
    }

    #[test]
    fn a_request_no_turn_listens_to_is_declined() {
        let (out, sent) = mpsc::channel();
        let slot = Slot::default();
        let child = mock_agy::command("config")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn();
        *lock(&slot) = Some(Process {
            id: 1,
            child: Arc::new(Mutex::new(child.unwrap())),
            out,
            ready: Arc::default(),
            next_id: 1,
            pending: HashMap::new(),
            sessions: HashMap::from([("s".to_owned(), Session::default())]),
        });
        let options = json!([
            {"optionId": "allow", "kind": "allow_once"},
            {"optionId": "deny", "kind": "reject_once"},
        ]);
        let ask = json!({
            "id": "7", "method": "session/request_permission",
            "params": {"sessionId": "s", "options": options},
        });
        receive(&slot, 1, ask);
        let answer = sent.try_recv().unwrap();
        assert_eq!(answer["id"], "7");
        assert_eq!(answer["result"]["outcome"]["optionId"], "deny");
        receive(&slot, 1, json!({"id": 9, "method": "fs/read_text_file"}));
        assert_eq!(sent.try_recv().unwrap()["error"]["code"], -32601);
        let child = lock(&slot).take().unwrap().child;
        lock(&child).wait().unwrap();
    }
}

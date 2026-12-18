//! `--acp` (issue 62): the program as an **ACP** (Agent Client Protocol) agent, so Paseo — or any
//! other ACP client — can drive it.
//!
//! A client such as Paseo starts `aharness --acp` as a child process and speaks JSON-RPC 2.0 to it
//! over standard input and output, one object per line, the way `mcp_serve.rs` does for MCP. What
//! this mode offers today:
//!
//! - `initialize` — protocol version 1, and what this agent can take: text and embedded context,
//!   no images and no audio (they are issue 63), and no `session/load` (that arrives with the
//!   histories in ACP-1, issue 62's second half).
//! - `session/new` — an agent for the folder the client names, reported with the three modes
//!   (`manual`, `auto`, `plan`) and the provider/model it would answer with.
//! - `session/prompt` — one turn: the tool calls and the answer go back as `session/update`
//!   notifications, then the reply carries the stop reason.
//! - `session/cancel` — stops the turn that is running.
//! - `session/set_mode` — switches `manual` / `auto` / `plan`.
//!
//! **Nothing is approved here yet.** Every question a tool would ask is answered no (with a line
//! on stderr), because the permission bridge — `session/request_permission`, and the owner's
//! Allow / Deny in the client — is ACP-1. Looking commands and the read tools still run, which is
//! the surface `--headless` has without `--write`.
//!
//! Two rules are kept on purpose, as in `mcp_serve.rs`:
//!
//! - **Only protocol on stdout.** Notes and errors go to standard error.
//! - **The agent stays on its own thread.** Its approval state is an `Rc` (see
//!   `tools::Approval`), so an `Agent` cannot be sent between threads once built. The session's
//!   thread builds it and owns it; the thread reading standard input only parses, forwards the
//!   requests, and cancels. Writes to the client are serialised behind one mutex, so the two
//!   threads never interleave half a line.

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::agent::{Agent, Observer, Outcome, StoreContext};
use crate::cancel::Cancel;
use crate::providers::Catalog;
use crate::store::Store;
use crate::tools::{Answer, Approver, Ask, Mode, ShellTasks, chat_tools, shared_mode};
use crate::turn_log::TurnLog;

/// The protocol version this server speaks: ACP 1, the one Paseo's clients send.
const PROTOCOL_VERSION: i64 = 1;

/// The name this agent gives itself in `initialize`.
const AGENT_NAME: &str = "aharness";

/// JSON-RPC error codes.
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// How much of a tool result goes back to the client. The REPL shows the same text it gives the
/// model, cut the same way, so a long `bash` output cannot bury the client's timeline.
const RESULT_SHOWN: usize = 4 * 1024;

/// What the server writes to: one line at a time, behind a mutex because the session's thread and
/// the thread reading standard input both write. Boxed so it can be carried without a type
/// parameter (`Bridge` is handed to the factory, which is a `dyn` function).
type Sink = Arc<Mutex<Box<dyn Write + Send>>>;

/// Writes one value as one line and flushes it. A write that fails (the client went away) is not
/// reported: the line that ends the input ends this server too.
fn write_json(out: &Sink, value: &Value) {
    let text = serde_json::to_string(value).expect("a JSON value serialises");
    let mut out = out.lock().unwrap_or_else(|e| e.into_inner());
    if out.write_all(text.as_bytes()).is_ok() && out.write_all(b"\n").is_ok() {
        let _ = out.flush();
    }
}

/// How long the owner has to answer a permission request before it is denied.
pub const PERMISSION_TIMEOUT: Duration = Duration::from_secs(120);

/// What the client answered a permission request with.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Chosen {
    AllowOnce,
    AllowSession,
    Deny,
}

/// One session's link back to the client (issue 62, ACP-1): the writer, the session id, and the
/// permission requests waiting for an answer. It is the [`Approver`] the agent's tools ask, so a
/// permission question travels to the client and blocks the tool call until the owner answers.
pub struct Bridge {
    out: Sink,
    session: String,
    /// Requests sent and not yet answered, by the id this server used.
    pending: Arc<Mutex<HashMap<String, Sender<Chosen>>>>,
    /// The number in the next request id. A string id (`aharness-perm-3`) cannot collide with a
    /// number the client chose.
    next: AtomicU64,
    timeout: Duration,
}

impl Bridge {
    fn new(out: Sink, session: String) -> Self {
        Self {
            out,
            session,
            pending: Arc::new(Mutex::new(HashMap::new())),
            next: AtomicU64::new(1),
            timeout: PERMISSION_TIMEOUT,
        }
    }

    /// The same bridge with another timeout (a test does not wait two minutes).
    fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The choices for one question: always "allow once" and "deny", and "allow for session" only
    /// when the tool says what an "always" would cover (aharness's own `Ask::always`).
    fn options(ask: &Ask) -> Vec<Value> {
        let mut options = vec![json!({
            "optionId": "allow_once",
            "name": "Allow once",
            "kind": "allow_once",
        })];
        if let Some(covers) = ask.always {
            options.push(json!({
                "optionId": "allow_session",
                "name": format!("Always allow {covers}"),
                "kind": "allow_always",
            }));
        }
        options.push(json!({
            "optionId": "deny",
            "name": "Deny",
            "kind": "reject_once",
        }));
        options
    }

    /// Asks the client and waits for the answer. Everything but an allow is a no: an unknown
    /// option, a dismissal, a cancel and a timeout all refuse, which is the safe direction.
    fn ask_client(&self, ask: &Ask) -> Chosen {
        let id = format!("aharness-perm-{}", self.next.fetch_add(1, Ordering::SeqCst));
        let (send, wait) = std::sync::mpsc::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone(), send);
        write_json(
            &self.out,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/request_permission",
                "params": {
                    "sessionId": self.session,
                    "toolCall": {
                        "toolCallId": id,
                        "title": format!("{} {}", ask.question, ask.detail).trim().to_owned(),
                        "kind": "other",
                        "status": "pending",
                    },
                    "options": Bridge::options(ask),
                },
            }),
        );
        let chosen = wait.recv_timeout(self.timeout).unwrap_or_else(|_| {
            eprintln!(
                "acp: no answer to a permission request in {}s, so it is denied",
                self.timeout.as_secs()
            );
            Chosen::Deny
        });
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        chosen
    }

    /// Answers a request this server sent. `value` is the client's whole reply.
    fn resolve(&self, id: &str, value: &Value) -> bool {
        let sender = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        let Some(sender) = sender else {
            return false;
        };
        let chosen = match value
            .get("result")
            .and_then(|r| r.get("outcome"))
            .and_then(|o| o.get("outcome"))
            .and_then(Value::as_str)
        {
            Some("selected") => match value["result"]["outcome"]["optionId"].as_str() {
                Some("allow_once") => Chosen::AllowOnce,
                Some("allow_session") => Chosen::AllowSession,
                _ => Chosen::Deny,
            },
            _ => Chosen::Deny,
        };
        let _ = sender.send(chosen);
        true
    }

    /// Refuses every request still waiting (a cancel, or the input ending).
    fn deny_pending(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for (_, sender) in pending.drain() {
            let _ = sender.send(Chosen::Deny);
        }
    }
}

impl Approver for Bridge {
    fn approve(&self, ask: &Ask) -> Answer {
        match self.ask_client(ask) {
            Chosen::AllowOnce => Answer::Yes,
            // The tool's own "always" bookkeeping then covers the rest of the run, which is what
            // the terminal's "always" answer does.
            Chosen::AllowSession => Answer::Always,
            Chosen::Deny => Answer::No,
        }
    }
}

/// Builds an agent for a session's folder, on the session's own thread, wired to that session's
/// [`Bridge`] so its tools can ask the client. Tests pass their own so the protocol can be
/// exercised without a model; [`standard_agent`] is the real one.
pub type AgentFactory = Box<dyn FnMut(&Path, Cancel, &Arc<Bridge>) -> Result<Agent, String> + Send>;

/// One `session/prompt` turn, answered by the session's thread.
struct Command {
    /// The session this belongs to.
    session: String,
    kind: Kind,
}

enum Kind {
    /// A new session for this folder; the reply says which id it got and what it would answer with.
    New {
        cwd: PathBuf,
        reply: Sender<Result<Started, String>>,
    },
    /// One turn. The session's thread writes the updates and the reply itself.
    Prompt { id: Value, text: String },
    /// `manual`, `auto` or `plan`.
    SetMode { id: Value, mode: String },
    /// `provider/model`, from the list `session/new` reported.
    SetModel { id: Value, model: String },
}

/// What `session/new` answers with.
struct Started {
    id: String,
    /// The model in use, as the client knows it: `provider/model` (see [`model_id`]).
    model: Option<String>,
    /// Every model the owner has stored, from every saved provider (issue 65).
    models: Vec<Value>,
    mode: String,
    /// This session's bridge, for the reader thread to resolve permission answers with.
    bridge: Option<Arc<Bridge>>,
}

/// A model as one id the client can give back in `session/set_model`: `provider/model`. The
/// provider is part of it because two providers often offer the same model name, and because
/// switching the model is switching the provider with it.
fn model_id(provider: &str, model: &str) -> String {
    format!("{provider}/{model}")
}

/// `provider/model` split back into the two, or `None` when it is not one of ours.
fn split_model_id(id: &str) -> Option<(&str, &str)> {
    id.split_once('/')
        .filter(|(p, m)| !p.is_empty() && !m.is_empty())
}

/// Every stored model of every saved provider that can be used, and the one in use. The same set
/// the terminal's flat `/model` list shows (issue 64), so a client offers what the owner has.
fn model_choices(agent: &mut Agent) -> (Vec<Value>, Option<String>) {
    let listed = agent.providers().unwrap_or_default();
    let current = agent
        .ready()
        .then(|| model_id(&agent.target().name, agent.model()));
    let saved: Vec<String> = listed
        .iter()
        .filter(|l| l.source == crate::providers::Source::Saved && l.def.is_ok())
        .map(|l| l.name.clone())
        .collect();
    let mut models = Vec::new();
    if let Ok(store) = agent.store_mut() {
        for name in saved {
            for stored in store.models_of(&name).unwrap_or_default() {
                let id = model_id(&name, &stored.model_id);
                models.push(json!({"modelId": id, "name": id}));
            }
        }
    }
    (models, current)
}

/// The session in use: an agent, and the id the client knows it by.
struct Live {
    id: String,
    agent: Agent,
}

/// Runs the agent server on `input`, answering on `output`, until `input` ends.
///
/// The caller keeps the terminal: this mode starts no chat and needs no screen.
pub fn serve<R, W>(input: R, output: W, factory: AgentFactory) -> io::Result<()>
where
    R: BufRead,
    W: Write + Send + 'static,
{
    serve_with_timeout(input, output, factory, PERMISSION_TIMEOUT)
}

/// [`serve`], with how long a permission request waits for the owner (a test does not wait two
/// minutes; nothing else changes).
pub fn serve_with_timeout<R, W>(
    input: R,
    output: W,
    mut factory: AgentFactory,
    permission_timeout: Duration,
) -> io::Result<()>
where
    R: BufRead,
    W: Write + Send + 'static,
{
    let out: Sink = Arc::new(Mutex::new(Box::new(output)));
    let cancel = Cancel::new();
    let (to_session, from_client) = std::sync::mpsc::channel::<Command>();
    let session_out = Arc::clone(&out);
    let session_cancel = cancel.clone();
    let session = std::thread::spawn(move || {
        run_session(
            from_client,
            session_out,
            &mut factory,
            session_cancel,
            permission_timeout,
        );
    });
    let result = read_loop(input, &out, &to_session, &cancel);
    // The sender goes, so the session's thread ends after the turn it may be running.
    drop(to_session);
    let _ = session.join();
    result
}

/// `--acp` from the command line: the real agent, on the terminal's own standard input and output.
pub fn run(db: &Path, log_dir: &Path, provider_dir: Option<PathBuf>) -> Result<(), String> {
    let (db, log_dir) = (db.to_path_buf(), log_dir.to_path_buf());
    let factory: AgentFactory = Box::new(move |cwd, cancel, bridge| {
        standard_agent(cwd, &db, &log_dir, provider_dir.clone(), cancel, bridge)
    });
    serve(io::stdin().lock(), io::stdout(), factory)
        .map_err(|e| format!("the connection failed: {e}"))
}

/// The agent a real session runs: the tools of a chat, the provider used last time, and the
/// system prompt the owner has switched on. It saves its chat like any other, so a prompt from an
/// ACP client is in `/sessions` afterwards.
fn standard_agent(
    cwd: &Path,
    db: &Path,
    log_dir: &Path,
    provider_dir: Option<PathBuf>,
    cancel: Cancel,
    bridge: &Arc<Bridge>,
) -> Result<Agent, String> {
    let log = TurnLog::create(log_dir).map_err(|e| format!("cannot create the log: {e}"))?;
    let store = Store::open(db).map_err(|e| format!("cannot open {}: {e}", db.display()))?;
    let approval = shared_mode(Mode::Manual);
    // Every question a tool would ask travels to the client as `session/request_permission`
    // (issue 62, ACP-1); the owner's Allow / Deny is the answer.
    let approver: std::rc::Rc<dyn Approver> = std::rc::Rc::new(AcpApprover(Arc::clone(bridge)));
    let shells = ShellTasks::new();
    let tools = chat_tools(
        cwd,
        db,
        std::rc::Rc::clone(&approval),
        std::rc::Rc::clone(&approver),
        cancel.clone(),
        shells.clone(),
    );
    let catalog = Catalog {
        provider_dir,
        build: Box::new(crate::providers::build),
    };
    let mut agent = Agent::new("", Box::new(crate::provider::NoProvider), tools, log)
        .with_catalog(catalog)
        .with_approval(approval)
        .with_cancel(cancel)
        .with_shells(shells)
        .with_store(
            store,
            StoreContext {
                cwd: cwd.display().to_string(),
            },
        );
    // Provider files first, so a name saved in the database resolves the same way as in the chat.
    let _ = agent.import_provider_files();
    let _ = agent.use_remembered_provider();
    let _ = agent.load_prompt();
    agent
        .new_chat()
        .map_err(|why| format!("cannot start a chat: {why}"))?;
    Ok(agent)
}

/// The bridge, as the tools see it. `Bridge` is shared with the reader thread, so this holds an
/// `Arc` rather than moving it.
struct AcpApprover(Arc<Bridge>);

impl Approver for AcpApprover {
    fn approve(&self, ask: &Ask) -> Answer {
        self.0.approve(ask)
    }
}

/// Reads every line of `input` and answers or forwards it. Returns when `input` ends.
fn read_loop<R: BufRead>(
    mut input: R,
    out: &Sink,
    to_session: &Sender<Command>,
    cancel: &Cancel,
) -> io::Result<()> {
    let mut live: Option<String> = None;
    let mut bridge: Option<Arc<Bridge>> = None;
    let mut minted = 0u32;
    let mut raw = Vec::new();
    loop {
        raw.clear();
        if input.read_until(b'\n', &mut raw)? == 0 {
            return Ok(());
        }
        let line = match std::str::from_utf8(&raw) {
            Ok(line) if line.trim().is_empty() => continue,
            Ok(line) => line.trim().to_owned(),
            Err(_) => {
                write_json(
                    out,
                    &error(&Value::Null, PARSE_ERROR, "the line is not UTF-8"),
                );
                continue;
            }
        };
        let message: Value = match serde_json::from_str(&line) {
            Ok(message) => message,
            Err(e) => {
                write_json(
                    out,
                    &error(&Value::Null, PARSE_ERROR, &format!("parse error: {e}")),
                );
                continue;
            }
        };
        let Some(object) = message.as_object() else {
            write_json(
                out,
                &error(&Value::Null, INVALID_REQUEST, "a message is a JSON object"),
            );
            continue;
        };
        let method = object
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let params = object.get("params").cloned().unwrap_or(Value::Null);
        // `session/cancel` is a notification: no id, and no answer. Anything else without an id
        // is a notification this server does not act on.
        // An answer from the client to a request this server sent (`session/request_permission`).
        // It has an id and no method.
        if !object.contains_key("method")
            && let Some(id) = object.get("id")
            && let Some(answered) = id.as_str()
        {
            if let Some(bridge) = &bridge {
                bridge.resolve(answered, &message);
            }
            continue;
        }
        let Some(id) = object.get("id") else {
            if method == "session/cancel"
                && live.is_some()
                && params.get("sessionId").and_then(Value::as_str) == live.as_deref()
            {
                cancel.cancel();
                // A question the owner has not answered is a no when the turn is stopped.
                if let Some(bridge) = &bridge {
                    bridge.deny_pending();
                }
            }
            continue;
        };
        match method {
            "initialize" => write_json(out, &ok(id, initialized(&params))),
            "authenticate" => write_json(out, &ok(id, json!({}))),
            "ping" => write_json(out, &ok(id, json!({}))),
            "session/new" => {
                let cwd = match params.get("cwd").and_then(Value::as_str) {
                    Some(cwd) if Path::new(cwd).is_dir() => PathBuf::from(cwd),
                    Some(cwd) => {
                        write_json(
                            out,
                            &error(id, INVALID_PARAMS, &format!("cwd is not a folder: {cwd}")),
                        );
                        continue;
                    }
                    None => {
                        write_json(out, &error(id, INVALID_PARAMS, "session/new needs a cwd"));
                        continue;
                    }
                };
                minted += 1;
                let wanted = format!("acp-{minted}");
                let (reply, answer) = std::sync::mpsc::channel();
                if to_session
                    .send(Command {
                        session: wanted.clone(),
                        kind: Kind::New { cwd, reply },
                    })
                    .is_err()
                {
                    write_json(out, &error(id, INVALID_REQUEST, "the agent has stopped"));
                    return Ok(());
                }
                match answer.recv() {
                    Ok(Ok(started)) => {
                        let model = match &started.model {
                            None => Value::Null,
                            Some(current) => json!({
                                "currentModelId": current,
                                "availableModels": started.models,
                            }),
                        };
                        live = Some(started.id.clone());
                        // The session thread makes the bridge; this is the reader's handle to it
                        // so an answer can find the request waiting on it.
                        bridge = started.bridge;
                        write_json(
                            out,
                            &ok(
                                id,
                                json!({
                                    "sessionId": started.id,
                                    "modes": {
                                        "currentModeId": started.mode,
                                        "availableModes": modes(),
                                    },
                                    "models": model,
                                }),
                            ),
                        );
                    }
                    Ok(Err(why)) => write_json(out, &error(id, INVALID_PARAMS, &why)),
                    Err(_) => {
                        write_json(out, &error(id, INVALID_REQUEST, "the agent has stopped"));
                        return Ok(());
                    }
                }
            }
            "session/prompt" => {
                let session = match params.get("sessionId").and_then(Value::as_str) {
                    Some(session) if Some(session) == live.as_deref() => session.to_owned(),
                    Some(session) => {
                        write_json(
                            out,
                            &error(id, INVALID_PARAMS, &format!("no session {session} here")),
                        );
                        continue;
                    }
                    None => {
                        write_json(
                            out,
                            &error(id, INVALID_PARAMS, "session/prompt needs a sessionId"),
                        );
                        continue;
                    }
                };
                let (text, notes) = prompt_text(&params);
                if text.trim().is_empty() {
                    write_json(
                        out,
                        &error(
                            id,
                            INVALID_PARAMS,
                            "the prompt has nothing this agent can read (text, or an embedded resource)",
                        ),
                    );
                    continue;
                }
                let text = if notes.is_empty() {
                    text
                } else {
                    format!("{text}\n\n{}", notes.join("\n"))
                };
                if to_session
                    .send(Command {
                        session,
                        kind: Kind::Prompt {
                            id: id.clone(),
                            text,
                        },
                    })
                    .is_err()
                {
                    write_json(out, &error(id, INVALID_REQUEST, "the agent has stopped"));
                    return Ok(());
                }
            }
            "session/set_model" => {
                let session = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if Some(session.as_str()) != live.as_deref() {
                    write_json(
                        out,
                        &error(id, INVALID_PARAMS, &format!("no session {session} here")),
                    );
                    continue;
                }
                let model = params
                    .get("modelId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if to_session
                    .send(Command {
                        session,
                        kind: Kind::SetModel {
                            id: id.clone(),
                            model,
                        },
                    })
                    .is_err()
                {
                    write_json(out, &error(id, INVALID_REQUEST, "the agent has stopped"));
                    return Ok(());
                }
            }
            "session/set_mode" => {
                let session = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if Some(session.as_str()) != live.as_deref() {
                    write_json(
                        out,
                        &error(id, INVALID_PARAMS, &format!("no session {session} here")),
                    );
                    continue;
                }
                let mode = params
                    .get("modeId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if to_session
                    .send(Command {
                        session,
                        kind: Kind::SetMode {
                            id: id.clone(),
                            mode,
                        },
                    })
                    .is_err()
                {
                    write_json(out, &error(id, INVALID_REQUEST, "the agent has stopped"));
                    return Ok(());
                }
            }
            other => write_json(
                out,
                &error(id, METHOD_NOT_FOUND, &format!("method not found: {other}")),
            ),
        }
    }
}

/// The answer to `initialize`: what this server is, the version it speaks, and — from the client's
/// own `protocolVersion` when that is this one — the capabilities in [`agent_capabilities`].
fn initialized(params: &Value) -> Value {
    let asked = params.get("protocolVersion").and_then(Value::as_i64);
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "agentCapabilities": agent_capabilities(),
        "agentInfo": {"name": AGENT_NAME, "title": "Another Harness", "version": env!("CARGO_PKG_VERSION")},
        "authMethods": [],
        // Kept for the log line a client shows; the version this server answers with is its own.
        "_meta": {"clientProtocolVersion": asked},
    })
}

/// What this agent can take. `image` and `audio` stay false until issue 63 teaches both providers
/// to carry them; `embeddedContext` is true because an embedded resource's text is just text.
fn agent_capabilities() -> Value {
    json!({
        "loadSession": false,
        "promptCapabilities": {"image": false, "audio": false, "embeddedContext": true},
    })
}

/// The three modes the client may switch between (see [`Kind::SetMode`]).
fn modes() -> Value {
    json!([
        {"id": "manual", "name": "Manual", "description": Mode::Manual.describe()},
        {"id": "auto", "name": "Auto", "description": Mode::Auto.describe()},
        {"id": "plan", "name": "Plan", "description": "look only: nothing is changed, a plan is written"},
    ])
}

/// The text of a prompt, and one line per part this agent could not read.
///
/// ACP prompts are content blocks, not a string. `text` and an embedded `resource`'s text are the
/// prompt; a `resource_link` is named (the agent can open it itself when the folder allows);
/// `image` and `audio` are said to be unreadable rather than silently dropped, so the model knows
/// the client attached something (issue 63 makes them readable).
fn prompt_text(params: &Value) -> (String, Vec<String>) {
    let mut text = String::new();
    let mut notes = Vec::new();
    let blocks = params
        .get("prompt")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(part) = block.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(part);
                }
            }
            Some("resource") => {
                let resource = block.get("resource").unwrap_or(&Value::Null);
                let uri = resource
                    .get("uri")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match resource.get("text").and_then(Value::as_str) {
                    Some(part) => {
                        text.push_str(&format!("\n\n[resource {uri}]\n{part}"));
                    }
                    None => notes.push(format!(
                        "[the client attached the resource {uri}, which is not text]"
                    )),
                }
            }
            Some("resource_link") => {
                let uri = block.get("uri").and_then(Value::as_str).unwrap_or_default();
                let name = block.get("name").and_then(Value::as_str).unwrap_or(uri);
                notes.push(format!("[the client attached the file {name} at {uri}]"));
            }
            Some(other @ ("image" | "audio")) => notes.push(format!(
                "[the client attached {other} content, which this agent cannot read yet (issue 63)]"
            )),
            Some(other) => notes.push(format!(
                "[the client attached {other} content, which this agent does not know]"
            )),
            None => notes.push("[the client sent a content block with no type]".to_owned()),
        }
    }
    (text.trim_start().to_owned(), notes)
}

/// The session's thread: it builds the agent (only this thread may own it, see the top of this
/// file) and runs one command at a time.
fn run_session(
    from_client: Receiver<Command>,
    out: Sink,
    factory: &mut AgentFactory,
    cancel: Cancel,
    permission_timeout: Duration,
) {
    let mut live: Option<Live> = None;
    while let Ok(command) = from_client.recv() {
        let Kind::New { cwd, reply } = command.kind else {
            let Some(current) = live.as_mut().filter(|l| l.id == command.session) else {
                continue;
            };
            match command.kind {
                Kind::Prompt { id, text } => {
                    cancel.reset();
                    let mut updates = Updates {
                        out: Arc::clone(&out),
                        session: current.id.clone(),
                    };
                    let outcome = current.agent.send(&text, &mut updates);
                    let (reason, said) = stopping(&outcome);
                    if let Some(said) = said {
                        message_chunk(&out, &current.id, &said);
                    }
                    write_json(&out, &ok(&id, json!({"stopReason": reason})));
                }
                Kind::SetMode { id, mode } => {
                    let why = match mode.as_str() {
                        // The mode is for this run only: the owner's saved default is theirs.
                        "manual" => {
                            current.agent.set_run_approval(Mode::Manual);
                            None
                        }
                        "auto" => {
                            current.agent.set_run_approval(Mode::Auto);
                            None
                        }
                        "plan" => {
                            current.agent.set_planning(true);
                            None
                        }
                        other => Some(format!("unknown mode '{other}'")),
                    };
                    match why {
                        Some(why) => write_json(&out, &error(&id, INVALID_PARAMS, &why)),
                        None => {
                            // Tell the client what the agent is in now, so a mode chip in its
                            // screen matches what the tools will do (issue 62, ACP-1).
                            update(
                                &out,
                                &current.id,
                                json!({
                                    "sessionUpdate": "current_mode_update",
                                    "currentModeId": mode_of(&current.agent),
                                }),
                            );
                            write_json(&out, &ok(&id, json!({})));
                        }
                    }
                }
                Kind::SetModel { id, model } => match split_model_id(&model) {
                    Some((provider, model)) => {
                        match current.agent.switch_provider_with(provider, Some(model)) {
                            Ok(_) => write_json(&out, &ok(&id, json!({}))),
                            Err(why) => write_json(&out, &error(&id, INVALID_PARAMS, &why)),
                        }
                    }
                    None => write_json(
                        &out,
                        &error(
                            &id,
                            INVALID_PARAMS,
                            &format!("'{model}' is not a model of this agent: give provider/model"),
                        ),
                    ),
                },
                Kind::New { .. } => unreachable!("the new-session command was taken above"),
            }
            continue;
        };
        // A new session replaces the old one: one live session per process, which is what a
        // client does anyway (it starts one process per agent).
        live = None;
        // This session's link to the client: its tools ask the owner through it.
        let bridge = Arc::new(
            Bridge::new(Arc::clone(&out), command.session.clone()).with_timeout(permission_timeout),
        );
        match factory(&cwd, cancel.clone(), &bridge) {
            Ok(mut agent) => {
                let (models, model) = model_choices(&mut agent);
                let started = Started {
                    id: command.session,
                    model,
                    models,
                    mode: mode_of(&agent),
                    bridge: Some(Arc::clone(&bridge)),
                };
                live = Some(Live {
                    id: started.id.clone(),
                    agent,
                });
                let _ = reply.send(Ok(started));
            }
            Err(why) => {
                let _ = reply.send(Err(why));
            }
        }
    }
}

/// The mode the agent is in now, as the client knows it.
fn mode_of(agent: &Agent) -> String {
    if agent.planning() {
        "plan".to_owned()
    } else {
        agent.approval_mode().name().to_owned()
    }
}

/// The stop reason for a finished turn, and what to put on the client's timeline: the answer, or
/// why the turn failed (ACP has no failure stop reason, so the message carries it).
fn stopping(outcome: &Outcome) -> (&'static str, Option<String>) {
    match outcome {
        Outcome::Answer(text) => ("end_turn", Some(text.clone())),
        Outcome::Cancelled => ("cancelled", None),
        Outcome::CapReached { .. } | Outcome::LoopStopped { .. } => ("max_turn_requests", None),
        Outcome::Failed(why) => ("refusal", Some(format!("error: {why}"))),
    }
}

/// The tool calls and their results, as the client sees them.
struct Updates {
    out: Sink,
    session: String,
}

impl Observer for Updates {
    fn tool_call(&mut self, call: &kernel::ToolCall) {
        let raw = serde_json::from_str::<Value>(&call.arguments)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({"arguments": call.arguments}));
        update(
            &self.out,
            &self.session,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": call.id,
                "title": title(&call.name, &call.arguments),
                "kind": kind_of(&call.name),
                "status": "pending",
                "rawInput": raw,
            }),
        );
    }

    fn tool_result(&mut self, call: &kernel::ToolCall, result: &str) {
        // ACP's own `failed` would need a reliable sign that the tool failed; aharness gives the
        // model the failure as ordinary text, so the update says the call finished and carries
        // that text, which is exactly what was said.
        update(
            &self.out,
            &self.session,
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": call.id,
                "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": short(result)}}],
            }),
        );
    }

    fn warning(&mut self, text: &str) {
        eprintln!("acp: {text}");
    }
}

/// What the client shows as the call's title: the tool and the start of its arguments.
fn title(name: &str, arguments: &str) -> String {
    let detail: String = arguments.trim().chars().take(80).collect();
    if detail.is_empty() {
        name.to_owned()
    } else {
        format!("{name} {detail}")
    }
}

/// ACP's own tool kinds, from the tool's name in aharness.
fn kind_of(tool: &str) -> &'static str {
    match tool {
        "read_file" => "read",
        "create_file" | "write_file" | "edit_file" => "edit",
        "delete_file" => "delete",
        "bash" => "execute",
        "grep" | "find" | "search_chats" => "search",
        "steps" | "task" => "think",
        "glossary_propose" | "context_propose" => "edit",
        _ => "other",
    }
}

/// A tool result as the client shows it.
fn short(text: &str) -> String {
    if text.len() <= RESULT_SHOWN {
        return text.to_owned();
    }
    let mut cut = RESULT_SHOWN;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}\n[... {} bytes omitted ...]",
        &text[..cut],
        text.len() - cut
    )
}

/// One `session/update` notification.
fn update(out: &Sink, session: &str, update: Value) {
    write_json(
        out,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": session, "update": update},
        }),
    );
}

/// The model's answer, as one chunk. The provider is not asked to stream (see `provider.rs`), so
/// a chunk is a whole message: the client still renders it in the timeline.
fn message_chunk(out: &Sink, session: &str, text: &str) {
    update(
        out,
        session,
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": text},
        }),
    );
}

/// A JSON-RPC reply.
fn ok(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// A JSON-RPC error reply.
fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{ScriptedProvider, Shared};
    use crate::provider::{Provider, ProviderError, Reply};
    use crate::tools::testutil::Scratch;

    /// A writer several threads hand lines to, readable after the server has finished.
    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<u8>>>);

    impl Write for Lines {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Lines {
        fn messages(&self) -> Vec<Value> {
            let text = String::from_utf8(self.0.lock().unwrap().clone()).expect("utf-8 output");
            text.lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| serde_json::from_str(line).expect("a JSON line"))
                .collect()
        }
    }

    type Script = Vec<Result<Reply, Box<ProviderError>>>;

    /// The agent of a test session: the chat's tools against the scratch folder's database, and a
    /// provider that plays the script back. `dir` is the folder and the database's own folder.
    fn test_agent(
        cwd: &Path,
        dir: &Path,
        cancel: Cancel,
        bridge: &Arc<Bridge>,
        provider: Box<dyn Provider>,
    ) -> Result<Agent, String> {
        let db = dir.join("harness.db");
        let log = TurnLog::create(dir).map_err(|e| e.to_string())?;
        let store = Store::open(&db).map_err(|e| e.to_string())?;
        let approval = shared_mode(Mode::Manual);
        let approver: std::rc::Rc<dyn Approver> = std::rc::Rc::new(AcpApprover(Arc::clone(bridge)));
        let shells = ShellTasks::new();
        let tools = chat_tools(
            cwd,
            &db,
            std::rc::Rc::clone(&approval),
            std::rc::Rc::clone(&approver),
            cancel.clone(),
            shells.clone(),
        );
        let mut agent = Agent::new("m", provider, tools, log)
            .with_catalog(crate::providers::Catalog {
                provider_dir: None,
                build: Box::new(|_| Box::new(ScriptedProvider::new(Vec::new()))),
            })
            .with_target("scripted", "http://127.0.0.1:1/v1")
            .with_approval(approval)
            .with_cancel(cancel)
            .with_shells(shells)
            .with_store(
                store,
                StoreContext {
                    cwd: cwd.display().to_string(),
                },
            );
        agent.new_chat().map_err(|e| e.to_string())?;
        Ok(agent)
    }

    /// A saved provider with two stored models, for the flat model list.
    fn saved_models(agent: &mut Agent) {
        use crate::config::ApiStyle;
        let def = crate::providers::ProviderDef {
            name: "saved".to_owned(),
            base_url: "http://saved.example/v1".to_owned(),
            model: "saved-one".to_owned(),
            api_key: None,
            router: kernel::RouterOptions::default(),
            api: ApiStyle::OpenAi,
        };
        agent.add_provider(def).unwrap();
        let store = agent.store_mut().unwrap();
        store.add_model("saved", "saved-two", "saved-two").unwrap();
    }

    /// A client that talks back: it answers `session/request_permission` while the server waits,
    /// which a batch of pre-written lines cannot do. Input goes through a pipe, output is read
    /// from [`Lines`] as it appears.
    struct Client {
        to_server: std::io::PipeWriter,
        out: Lines,
        server: Option<std::thread::JoinHandle<io::Result<()>>>,
        /// What every permission request is answered with, or `None` to leave it unanswered and
        /// let the timeout decide.
        answer: Option<&'static str>,
        seen: Vec<Value>,
    }

    impl Client {
        fn start(dir: &Scratch, script: Script, answer: Option<&'static str>) -> Self {
            let (from_client, on_stdin) = std::io::pipe().expect("a pipe");
            let (factory, _) = scripted(dir, script);
            let out = Lines::default();
            let write = out.clone();
            let server = std::thread::spawn(move || {
                serve_with_timeout(
                    std::io::BufReader::new(from_client),
                    write,
                    factory,
                    Duration::from_millis(300),
                )
            });
            Self {
                to_server: on_stdin,
                out,
                server: Some(server),
                answer,
                seen: Vec::new(),
            }
        }

        fn send(&mut self, value: &Value) {
            writeln!(self.to_server, "{value}").expect("the server is reading");
            self.to_server.flush().expect("the server is reading");
        }

        /// Answers the permission requests that have appeared, and returns the messages that were
        /// not one of them.
        fn pump(&mut self) -> Vec<Value> {
            let mut replies = Vec::new();
            loop {
                let messages = self.out.messages();
                if messages.len() <= self.seen.len() {
                    return replies;
                }
                let fresh = messages[self.seen.len()..].to_vec();
                self.seen = messages;
                let mut answered = false;
                for message in fresh {
                    if message["method"] == json!("session/request_permission") {
                        if let Some(choice) = self.answer {
                            self.send(&json!({
                                "jsonrpc": "2.0",
                                "id": message["id"],
                                "result": {"outcome": {"outcome": "selected", "optionId": choice}},
                            }));
                            answered = true;
                        }
                        continue;
                    }
                    replies.push(message);
                }
                if !answered {
                    return replies;
                }
            }
        }

        /// Waits for the answer to the request with this id (a turn takes a moment).
        fn wait_for(&mut self, id: i64) -> Value {
            for _ in 0..800 {
                let found = self.pump().into_iter().find(|m| m["id"] == json!(id));
                if let Some(found) = found {
                    return found;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("no answer to request {id}");
        }

        fn finish(mut self) -> Vec<Value> {
            drop(self.to_server);
            let out = self.out.clone();
            if let Some(server) = self.server.take() {
                server
                    .join()
                    .expect("the server thread ends")
                    .expect("no io error");
            }
            let messages = out.messages();
            messages
                .into_iter()
                .filter(|m| m.get("id").is_some() || m.get("method").is_some())
                .collect()
        }
    }

    /// A factory that plays `script` back and records what the model was sent.
    fn scripted(dir: &Scratch, script: Script) -> (AgentFactory, Shared<Vec<Vec<u8>>>) {
        let dir = dir.path().to_path_buf();
        let provider = ScriptedProvider::new(script);
        let seen = provider.requests();
        let mut provider = Some(provider);
        let factory: AgentFactory = Box::new(move |cwd, cancel, bridge| {
            let provider = provider
                .take()
                .unwrap_or_else(|| ScriptedProvider::new(Vec::new()));
            test_agent(cwd, &dir, cancel, bridge, Box::new(provider))
        });
        (factory, seen)
    }

    /// Serves these lines and returns the lines the server answered with.
    fn serve_lines(dir: &Scratch, lines: &[Value], script: Script) -> Vec<Value> {
        let input: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let out = Lines::default();
        let (factory, _) = scripted(dir, script);
        serve(io::Cursor::new(input.into_bytes()), out.clone(), factory).expect("the server runs");
        out.messages()
    }

    fn request(id: i64, method: &str, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    }

    fn new_session(id: i64, dir: &Scratch) -> Value {
        request(
            id,
            "session/new",
            json!({"cwd": dir.path().display().to_string(), "mcpServers": []}),
        )
    }

    fn prompt(id: i64, blocks: Value) -> Value {
        request(
            id,
            "session/prompt",
            json!({"sessionId": "acp-1", "prompt": blocks}),
        )
    }

    fn replies_of(messages: &[Value], id: i64) -> Vec<Value> {
        messages
            .iter()
            .filter(|m| m["id"] == json!(id))
            .cloned()
            .collect()
    }

    fn updates(messages: &[Value]) -> Vec<Value> {
        messages
            .iter()
            .filter(|m| m["method"] == json!("session/update"))
            .map(|m| m["params"]["update"].clone())
            .collect()
    }

    #[test]
    fn initialize_says_what_this_agent_is_and_what_it_can_read() {
        let dir = Scratch::new("acp-initialize");
        let messages = serve_lines(
            &dir,
            &[request(1, "initialize", json!({"protocolVersion": 1}))],
            vec![],
        );
        let reply = &replies_of(&messages, 1)[0]["result"];
        assert_eq!(reply["protocolVersion"], json!(1));
        assert_eq!(reply["agentCapabilities"]["loadSession"], json!(false));
        assert_eq!(
            reply["agentCapabilities"]["promptCapabilities"],
            json!({"image": false, "audio": false, "embeddedContext": true})
        );
        assert_eq!(reply["authMethods"], json!([]));
        assert_eq!(reply["agentInfo"]["name"], json!("aharness"));
    }

    #[test]
    fn a_new_session_reports_the_three_modes_and_the_model() {
        let dir = Scratch::new("acp-new-session");
        let messages = serve_lines(&dir, &[new_session(2, &dir)], vec![]);
        let result = &replies_of(&messages, 2)[0]["result"];
        assert_eq!(result["sessionId"], json!("acp-1"));
        assert_eq!(result["modes"]["currentModeId"], json!("manual"));
        let ids: Vec<&str> = result["modes"]["availableModes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|mode| mode["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["manual", "auto", "plan"]);
        assert_eq!(result["models"]["currentModelId"], json!("scripted/m"));
    }

    #[test]
    fn a_new_session_offers_every_stored_model_of_every_saved_provider() {
        let dir = Scratch::new("acp-models");
        let dir_path = dir.path().to_path_buf();
        let mut provider = Some(ScriptedProvider::new(vec![]));
        // The agent is made by the factory, so the provider is added there.
        let factory: AgentFactory = Box::new(move |cwd, cancel, bridge| {
            let provider = provider
                .take()
                .map(|p| Box::new(p) as Box<dyn Provider>)
                .unwrap_or_else(|| Box::new(ScriptedProvider::new(vec![])));
            let mut agent = test_agent(cwd, &dir_path, cancel, bridge, provider)?;
            saved_models(&mut agent);
            Ok(agent)
        });
        let lines = [new_session(1, &dir)];
        let input: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let out = Lines::default();
        serve(io::Cursor::new(input.into_bytes()), out.clone(), factory).expect("the server runs");
        let result = &replies_of(&out.messages(), 1)[0]["result"];
        let ids: Vec<&str> = result["models"]["availableModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["modelId"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            ["saved/saved-one", "saved/saved-two"],
            "every stored model, named provider/model"
        );
    }

    #[test]
    fn set_model_switches_the_provider_with_the_model() {
        let dir = Scratch::new("acp-set-model");
        let dir_path = dir.path().to_path_buf();
        let provider = ScriptedProvider::new(vec![]);
        let mut once = Some(provider);
        let factory: AgentFactory = Box::new(move |cwd, cancel, bridge| {
            let provider = once
                .take()
                .map(|p| Box::new(p) as Box<dyn Provider>)
                .unwrap_or_else(|| Box::new(ScriptedProvider::new(vec![])));
            let mut agent = test_agent(cwd, &dir_path, cancel, bridge, provider)?;
            saved_models(&mut agent);
            Ok(agent)
        });
        let lines = [
            new_session(1, &dir),
            request(
                2,
                "session/set_model",
                json!({"sessionId": "acp-1", "modelId": "saved/saved-two"}),
            ),
            request(
                3,
                "session/set_model",
                json!({"sessionId": "acp-1", "modelId": "nowhere"}),
            ),
        ];
        let input: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let out = Lines::default();
        serve(io::Cursor::new(input.into_bytes()), out.clone(), factory).expect("the server runs");
        let messages = out.messages();
        assert_eq!(replies_of(&messages, 2)[0]["result"], json!({}));
        assert!(
            replies_of(&messages, 3)[0]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("provider/model")
        );
    }

    #[test]
    fn a_prompt_streams_the_tool_call_its_result_and_the_answer() {
        let dir = Scratch::new("acp-prompt");
        std::fs::write(dir.path().join("notes.txt"), "the ledger is closed\n").unwrap();
        let script = vec![
            ScriptedProvider::tool_call("c1", "read_file", r#"{"path":"notes.txt"}"#),
            ScriptedProvider::text("the file says the ledger is closed"),
        ];
        let messages = serve_lines(
            &dir,
            &[
                new_session(1, &dir),
                prompt(2, json!([{"type": "text", "text": "read notes.txt"}])),
            ],
            script,
        );
        assert_eq!(
            replies_of(&messages, 2)[0]["result"]["stopReason"],
            json!("end_turn")
        );
        let updates = updates(&messages);
        assert_eq!(updates[0]["sessionUpdate"], json!("tool_call"));
        assert_eq!(updates[0]["toolCallId"], json!("c1"));
        assert_eq!(updates[0]["kind"], json!("read"));
        assert_eq!(updates[1]["sessionUpdate"], json!("tool_call_update"));
        assert_eq!(updates[1]["status"], json!("completed"));
        assert_eq!(
            updates[1]["content"][0]["content"]["text"],
            json!("the ledger is closed\n")
        );
        assert_eq!(updates[2]["sessionUpdate"], json!("agent_message_chunk"));
        assert_eq!(
            updates[2]["content"]["text"],
            json!("the file says the ledger is closed")
        );
    }

    #[test]
    fn a_command_the_owner_denies_does_not_run_and_the_client_sees_it() {
        let dir = Scratch::new("acp-denied");
        std::fs::write(dir.path().join("notes.txt"), "keep me\n").unwrap();
        let script = vec![
            ScriptedProvider::tool_call("c1", "bash", r#"{"command":"rm notes.txt"}"#),
            ScriptedProvider::text("I could not run it"),
        ];
        let mut client = Client::start(&dir, script, Some("deny"));
        client.send(&new_session(1, &dir));
        client.wait_for(1);
        client.send(&prompt(
            2,
            json!([{"type": "text", "text": "delete the notes"}]),
        ));
        let reply = client.wait_for(2);
        assert_eq!(reply["result"]["stopReason"], json!("end_turn"));
        let messages = client.finish();
        let updates = updates(&messages);
        assert_eq!(updates[0]["kind"], json!("execute"));
        let said = updates[1]["content"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(said.contains("denied by user"), "{said}");
        assert!(
            dir.path().join("notes.txt").exists(),
            "the file is untouched"
        );
    }

    #[test]
    fn a_command_the_owner_allows_once_runs() {
        let dir = Scratch::new("acp-allowed");
        let script = vec![
            ScriptedProvider::tool_call("c1", "bash", r#"{"command":"echo hello-from-bash"}"#),
            ScriptedProvider::text("done"),
        ];
        let mut client = Client::start(&dir, script, Some("allow_once"));
        client.send(&new_session(1, &dir));
        client.wait_for(1);
        client.send(&prompt(2, json!([{"type": "text", "text": "run it"}])));
        let reply = client.wait_for(2);
        assert_eq!(reply["result"]["stopReason"], json!("end_turn"));
        let messages = client.finish();
        let said = updates(&messages)[1]["content"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(said.contains("hello-from-bash"), "{said}");
    }

    #[test]
    fn a_request_nobody_answers_is_denied_when_the_time_runs_out() {
        let dir = Scratch::new("acp-timeout");
        std::fs::write(dir.path().join("keep.txt"), "keep me\n").unwrap();
        let script = vec![
            ScriptedProvider::tool_call("c1", "bash", r#"{"command":"rm keep.txt"}"#),
            ScriptedProvider::text("it was refused"),
        ];
        // `None`: the client never answers, so the 300ms timeout decides.
        let mut client = Client::start(&dir, script, None);
        client.send(&new_session(1, &dir));
        client.wait_for(1);
        client.send(&prompt(2, json!([{"type": "text", "text": "delete it"}])));
        let reply = client.wait_for(2);
        assert_eq!(reply["result"]["stopReason"], json!("end_turn"));
        let messages = client.finish();
        let said = updates(&messages)[1]["content"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(said.contains("denied by user"), "{said}");
        assert!(dir.path().join("keep.txt").exists());
    }

    #[test]
    fn the_options_offer_allow_for_session_only_when_the_tool_says_what_it_covers() {
        use crate::tools::Ask;
        let covered = Ask {
            question: "run this command?",
            detail: "git status",
            always: Some("`git` commands"),
            full: None,
        };
        let options = Bridge::options(&covered);
        let kinds: Vec<&str> = options
            .iter()
            .map(|o| o["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["allow_once", "allow_always", "reject_once"]);
        let once = Ask {
            question: "run this command?",
            detail: "rm x",
            always: None,
            full: None,
        };
        let options = Bridge::options(&once);
        let kinds: Vec<&str> = options
            .iter()
            .map(|o| o["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["allow_once", "reject_once"]);
    }

    #[test]
    fn an_image_is_named_in_the_prompt_instead_of_being_dropped_silently() {
        let dir = Scratch::new("acp-image");
        let (factory, seen) = scripted(
            &dir,
            vec![ScriptedProvider::text("no picture, I am afraid")],
        );
        let lines = [
            new_session(1, &dir),
            prompt(
                2,
                json!([
                    {"type": "text", "text": "what is this"},
                    {"type": "image", "data": "AAAA", "mimeType": "image/png"}
                ]),
            ),
        ];
        let input: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let out = Lines::default();
        serve(io::Cursor::new(input.into_bytes()), out.clone(), factory).expect("the server runs");
        let messages = out.messages();
        assert_eq!(
            replies_of(&messages, 2)[0]["result"]["stopReason"],
            json!("end_turn")
        );
        let sent = String::from_utf8(seen.borrow().last().unwrap().clone()).unwrap();
        assert!(sent.contains("what is this"), "{sent}");
        assert!(sent.contains("attached image"), "{sent}");
    }

    #[test]
    fn an_embedded_resource_is_read_and_a_link_is_named() {
        let dir = Scratch::new("acp-resource");
        let (factory, seen) = scripted(&dir, vec![ScriptedProvider::text("noted")]);
        let lines = [
            new_session(1, &dir),
            prompt(
                2,
                json!([
                    {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "alpha"}},
                    {"type": "resource_link", "uri": "file:///b.rs", "name": "b.rs"}
                ]),
            ),
        ];
        let input: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let out = Lines::default();
        serve(io::Cursor::new(input.into_bytes()), out.clone(), factory).expect("the server runs");
        let sent = String::from_utf8(seen.borrow().last().unwrap().clone()).unwrap();
        assert!(sent.contains("alpha"), "{sent}");
        assert!(sent.contains("b.rs"), "{sent}");
    }

    #[test]
    fn a_prompt_for_no_session_and_an_unknown_method_are_errors() {
        let dir = Scratch::new("acp-errors");
        let messages = serve_lines(
            &dir,
            &[
                prompt(1, json!([{"type": "text", "text": "hi"}])),
                request(2, "session/load", json!({"sessionId": "acp-1"})),
            ],
            vec![],
        );
        assert_eq!(
            replies_of(&messages, 1)[0]["error"]["message"],
            json!("no session acp-1 here")
        );
        assert_eq!(
            replies_of(&messages, 2)[0]["error"]["code"],
            json!(METHOD_NOT_FOUND)
        );
    }

    #[test]
    fn a_prompt_with_nothing_readable_is_refused() {
        let dir = Scratch::new("acp-empty");
        let messages = serve_lines(
            &dir,
            &[
                new_session(1, &dir),
                prompt(
                    2,
                    json!([{"type": "image", "data": "AAAA", "mimeType": "image/png"}]),
                ),
            ],
            vec![],
        );
        assert_eq!(
            replies_of(&messages, 2)[0]["error"]["code"],
            json!(INVALID_PARAMS)
        );
    }

    #[test]
    fn set_mode_takes_plan_and_refuses_a_mode_it_does_not_have() {
        let dir = Scratch::new("acp-mode");
        let messages = serve_lines(
            &dir,
            &[
                new_session(1, &dir),
                request(
                    2,
                    "session/set_mode",
                    json!({"sessionId": "acp-1", "modeId": "plan"}),
                ),
                request(
                    3,
                    "session/set_mode",
                    json!({"sessionId": "acp-1", "modeId": "sideways"}),
                ),
            ],
            vec![],
        );
        assert_eq!(replies_of(&messages, 2)[0]["result"], json!({}));
        assert_eq!(
            replies_of(&messages, 3)[0]["error"]["message"],
            json!("unknown mode 'sideways'")
        );
    }

    #[test]
    fn setting_the_mode_tells_the_client_what_the_mode_is_now() {
        let dir = Scratch::new("acp-mode-update");
        let messages = serve_lines(
            &dir,
            &[
                new_session(1, &dir),
                request(
                    2,
                    "session/set_mode",
                    json!({"sessionId": "acp-1", "modeId": "plan"}),
                ),
            ],
            vec![],
        );
        let update = updates(&messages)
            .into_iter()
            .find(|u| u["sessionUpdate"] == json!("current_mode_update"))
            .expect("a mode update");
        assert_eq!(update["currentModeId"], json!("plan"));
    }

    #[test]
    fn a_line_that_is_not_json_is_a_parse_error() {
        let dir = Scratch::new("acp-parse");
        let out = Lines::default();
        let (factory, _) = scripted(&dir, vec![]);
        serve(
            io::Cursor::new(b"not json\n".to_vec()),
            out.clone(),
            factory,
        )
        .expect("the server runs");
        assert_eq!(out.messages()[0]["error"]["code"], json!(PARSE_ERROR));
    }

    #[test]
    fn a_cancelled_turn_stops_with_the_cancelled_reason() {
        let dir = Scratch::new("acp-cancel");
        let dirp = dir.path().to_path_buf();
        let slot: Shared<Option<Cancel>> = Shared::new(None);
        let provider = ScriptedProvider::new(vec![ScriptedProvider::text("never arrives")])
            .cancelling_at(1, slot.clone());
        let mut provider = Some(provider);
        let slot_in = slot.clone();
        let factory: AgentFactory = Box::new(move |cwd, cancel, bridge| {
            *slot_in.borrow_mut() = Some(cancel.clone());
            let provider = provider
                .take()
                .unwrap_or_else(|| ScriptedProvider::new(Vec::new()));
            test_agent(cwd, &dirp, cancel, bridge, Box::new(provider))
        });
        let lines = [
            new_session(1, &dir),
            prompt(2, json!([{"type": "text", "text": "count to a million"}])),
        ];
        let input: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let out = Lines::default();
        serve(io::Cursor::new(input.into_bytes()), out.clone(), factory).expect("the server runs");
        let messages = out.messages();
        assert_eq!(
            replies_of(&messages, 2)[0]["result"]["stopReason"],
            json!("cancelled")
        );
        assert!(
            updates(&messages)
                .iter()
                .all(|u| u["sessionUpdate"] != json!("agent_message_chunk"))
        );
    }

    #[test]
    fn a_tool_kind_comes_from_the_tool_name() {
        assert_eq!(kind_of("read_file"), "read");
        assert_eq!(kind_of("edit_file"), "edit");
        assert_eq!(kind_of("delete_file"), "delete");
        assert_eq!(kind_of("bash"), "execute");
        assert_eq!(kind_of("grep"), "search");
        assert_eq!(kind_of("glossary"), "other");
    }

    #[test]
    fn a_long_result_is_cut_on_a_character_boundary() {
        let long = "é".repeat(RESULT_SHOWN);
        let cut = short(&long);
        assert!(cut.contains("bytes omitted"));
        assert_eq!(cut.chars().next(), Some('é'));
    }
}

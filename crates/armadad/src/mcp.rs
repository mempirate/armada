//! The thread and artifact tools ([`crate::threads`], [`crate::artifact_tools`]) for agents
//! that don't run in Nanocode: stdio MCP servers (`armadad mcp <thread id>` and
//! `armadad mcp artifacts <thread id>`) started by the agent's harness for each session.
//! Both forward every call to the daemon over a single loopback TCP listener.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nanocode_sync::oneshot;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::artifact_tools;
use crate::threads;

/// What the thread servers are called, before what tells them apart (see [`server_name`]).
const SERVER: &str = "armada_threads";
/// What the sibling artifact servers are called (see [`artifacts_server_name`]).
const ARTIFACTS_SERVER: &str = "armada_artifacts";
/// The variable that tells the server where the daemon takes calls.
const ADDR: &str = "ARMADA_THREADS_ADDR";
/// The MCP version offered to clients that don't name one.
const VERSION: &str = "2025-06-18";
/// The longest call the daemon reads, in bytes: covers a 512 KiB artifact body, JSON-escaped.
const CALL_LIMIT: u64 = 2 * 1024 * 1024;
/// How long a connection may take to say what it wants.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// A tool call on its way to the daemon, one line of JSON. The answer is another.
#[derive(Serialize, Deserialize)]
struct Asked {
    /// The thread whose agent called.
    thread: String,
    tool: String,
    #[serde(default)]
    arguments: Value,
}

type Answer = Result<String, String>;

fn thread_suffix(thread: &str) -> String {
    let digits: Vec<char> = thread.chars().filter(char::is_ascii_hexdigit).collect();
    let end: String = digits[digits.len().saturating_sub(8)..].iter().collect();
    format!("{end:0>8}")
}

/// What `thread`'s thread-tools server is called. Kept stable so resumed `agy` sessions keep
/// their tool names across restarts.
pub(crate) fn server_name(thread: &str) -> String {
    format!("{SERVER}_{}", thread_suffix(thread))
}

/// What `thread`'s sibling artifact-tools server is called.
pub(crate) fn artifacts_server_name(thread: &str) -> String {
    format!("{ARTIFACTS_SERVER}_{}", thread_suffix(thread))
}

/// Which of the thread tools a harness calls `name`, if it is one: harnesses put the server's
/// name first, as in `mcp_armada_threads_b8f7acaa_read_thread`.
pub(crate) fn thread_tool(name: &str) -> Option<&str> {
    match_server_tool(name, SERVER, &threads::TOOLS)
}

/// Which of the artifact tools a harness calls `name`, if it is one: e.g.
/// `mcp_armada_artifacts_b8f7acaa_create_artifact`.
pub(crate) fn artifact_tool(name: &str) -> Option<&str> {
    match_server_tool(name, ARTIFACTS_SERVER, &artifact_tools::TOOLS)
}

/// Any Armada MCP tool (thread or artifact).
pub(crate) fn armada_tool(name: &str) -> Option<&str> {
    thread_tool(name).or_else(|| artifact_tool(name))
}

fn match_server_tool<'a>(name: &'a str, server: &str, tools: &[&str]) -> Option<&'a str> {
    let name = name.strip_prefix("mcp_")?.strip_prefix(server)?;
    let (thread, tool) = name.strip_prefix('_')?.split_once('_')?;
    let ours = thread.len() == 8 && thread.bytes().all(|b| b.is_ascii_hexdigit());
    (ours && tools.contains(&tool)).then_some(tool)
}

/// How harnesses start the thread and artifact MCP servers.
#[derive(Clone)]
pub(crate) struct ThreadServer {
    program: PathBuf,
    addr: SocketAddr,
}

impl std::fmt::Debug for ThreadServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThreadServer")
            .field("program", &self.program)
            .field("addr", &self.addr)
            .finish()
    }
}

impl ThreadServer {
    /// Takes the servers' calls from now on, and answers them through `threads` and `artifacts`.
    pub(crate) fn start(
        threads_req: threads::Requests,
        artifacts_req: artifact_tools::Requests,
    ) -> std::io::Result<Self> {
        let program = std::env::current_exe()?;
        // Not the daemon's own address, which may not be a loopback one.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let addr = listener.local_addr()?;
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    // E.g. out of file descriptors: back off rather than spin.
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                };
                let threads_req = Arc::clone(&threads_req);
                let artifacts_req = Arc::clone(&artifacts_req);
                std::thread::spawn(move || answer(&stream, &threads_req, &artifacts_req));
            }
        });
        Ok(Self { program, addr })
    }

    /// The MCP servers for `thread`'s agent, as ACP's `mcpServers` lists them.
    pub(crate) fn for_thread(&self, thread: &str) -> Vec<Value> {
        let entry = |name: String, args: Vec<&str>| {
            json!({
                "name": name,
                "command": self.program,
                "args": args,
                "env": [{"name": ADDR, "value": self.addr.to_string()}],
            })
        };
        vec![
            entry(server_name(thread), vec!["mcp", thread]),
            entry(
                artifacts_server_name(thread),
                vec!["mcp", "artifacts", thread],
            ),
        ]
    }
}

fn dispatch_call<C>(
    parse: Result<C, String>,
    send: impl FnOnce(C, oneshot::Sender<Answer>),
) -> Answer {
    parse.and_then(|call| {
        let (reply, answer) = oneshot::channel();
        send(call, reply);
        answer
            .blocking_recv()
            .unwrap_or_else(|_| Err(threads::STOPPING.to_owned()))
    })
}

/// Answers the call that comes over `stream`.
fn answer(
    stream: &TcpStream,
    threads_req: &threads::Requests,
    artifacts_req: &artifact_tools::Requests,
) {
    let _ = stream.set_read_timeout(Some(CALL_TIMEOUT));
    let mut line = String::new();
    let Ok(bytes) = BufReader::new(stream.take(CALL_LIMIT)).read_line(&mut line) else {
        return;
    };
    if bytes == 0 {
        return;
    }
    let mut stream = stream;
    if !line.ends_with('\n') && bytes as u64 >= CALL_LIMIT {
        let err: Answer = Err(format!(
            "Tool call exceeded maximum size ({} KiB)",
            CALL_LIMIT / 1024
        ));
        let _ = writeln!(stream, "{}", json!(err));
        return;
    }
    // Anything else that connects (e.g. HTTP probe) is hung up on.
    let Ok(asked) = serde_json::from_str::<Asked>(&line) else {
        return;
    };
    let answer = if threads::TOOLS.contains(&asked.tool.as_str()) {
        dispatch_call(
            threads::Call::parse(&asked.tool, asked.arguments),
            |call, reply| {
                threads_req(threads::Request {
                    caller: asked.thread,
                    call,
                    reply,
                });
            },
        )
    } else if artifact_tools::TOOLS.contains(&asked.tool.as_str()) {
        dispatch_call(
            artifact_tools::Call::parse(&asked.tool, asked.arguments),
            |call, reply| {
                artifacts_req(artifact_tools::Request {
                    caller: asked.thread,
                    call,
                    reply,
                });
            },
        )
    } else {
        Err(format!("There is no tool `{}`", asked.tool))
    };
    let _ = writeln!(stream, "{}", json!(answer));
}

/// Asks the daemon at `addr`.
fn ask(addr: &str, asked: &Asked) -> Answer {
    let exchange = || -> std::io::Result<String> {
        let mut stream = TcpStream::connect(addr)?;
        writeln!(stream, "{}", json!(asked))?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line)?;
        Ok(line)
    };
    let line = exchange().map_err(|err| format!("Armada can't be reached: {err}"))?;
    serde_json::from_str(&line).unwrap_or_else(|_| Err("Armada didn't answer".to_owned()))
}

/// Serves the thread tools to `thread`'s agent on stdin and stdout, until stdin closes.
pub fn serve_thread_tools(thread: &str) -> std::io::Result<()> {
    serve_stdio(thread, SERVER, &threads::TOOLS, threads::describe_tool)
}

/// Serves the artifact tools to `thread`'s agent on stdin and stdout, until stdin closes.
pub fn serve_artifact_tools(thread: &str) -> std::io::Result<()> {
    serve_stdio(
        thread,
        ARTIFACTS_SERVER,
        &artifact_tools::TOOLS,
        artifact_tools::describe_tool,
    )
}

fn serve_stdio(
    thread: &str,
    server: &str,
    tools: &[&str],
    describe: fn(&str) -> (&'static str, Value),
) -> std::io::Result<()> {
    let addr = std::env::var(ADDR).unwrap_or_default();
    let ask = |tool: &str, arguments: Value| {
        let asked = Asked {
            thread: thread.to_owned(),
            tool: tool.to_owned(),
            arguments,
        };
        ask(&addr, &asked)
    };
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let Ok(message) = serde_json::from_str::<Value>(&line?) else {
            continue;
        };
        if let Some(reply) = reply(&message, server, tools, describe, &ask) {
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
    }
    Ok(())
}

/// The reply to a client's `message`, unless it's a notification.
fn reply(
    message: &Value,
    server: &str,
    tools: &[&str],
    describe: fn(&str) -> (&'static str, Value),
    ask: &impl Fn(&str, Value) -> Answer,
) -> Option<Value> {
    let id = message.get("id").filter(|id| !id.is_null())?;
    let method = message.get("method")?.as_str()?;
    let param = |name: &str| message.get("params").and_then(|params| params.get(name));
    let result = match method {
        "initialize" => json!({
            "protocolVersion": param("protocolVersion").cloned().unwrap_or_else(|| VERSION.into()),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": server, "version": env!("CARGO_PKG_VERSION")},
        }),
        "ping" => json!({}),
        "tools/list" => {
            let tools: Vec<Value> = tools
                .iter()
                .map(|&name| {
                    let (description, parameters) = describe(name);
                    json!({"name": name, "description": description, "inputSchema": parameters})
                })
                .collect();
            json!({"tools": tools})
        }
        "tools/call" => {
            let tool = param("name").and_then(Value::as_str).unwrap_or_default();
            let answer = ask(tool, param("arguments").cloned().unwrap_or_default());
            let failed = answer.is_err();
            let (Ok(text) | Err(text)) = answer;
            json!({"content": [{"type": "text", "text": text}], "isError": failed})
        }
        _ => {
            let error = json!({"code": -32601, "message": "Method not found"});
            return Some(json!({"jsonrpc": "2.0", "id": id, "error": error}));
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_reach_the_daemon_as_their_thread() {
        let thread_requests: threads::Requests = Arc::new(|request: threads::Request| {
            let answer = match request.call {
                threads::Call::List => Ok(format!("for {}", request.caller)),
                threads::Call::Read { id, before } => Err(format!("no {id} before {before:?}")),
                // Dropped, as when the daemon stops.
                threads::Call::Message { .. } => return,
            };
            request.reply.send(answer).unwrap();
        });
        let artifact_requests: artifact_tools::Requests =
            Arc::new(|request: artifact_tools::Request| {
                let answer = match request.call {
                    artifact_tools::Call::List { .. } => Ok(format!("artifacts for {}", request.caller)),
                    _ => Err("unhandled".into()),
                };
                request.reply.send(answer).unwrap();
            });
        let server = ThreadServer::start(thread_requests, artifact_requests).unwrap();
        let listed = server.for_thread("t-1");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["args"], json!(["mcp", "t-1"]));
        assert_eq!(listed[1]["args"], json!(["mcp", "artifacts", "t-1"]));
        let addr = listed[0]["env"][0]["value"].as_str().unwrap();
        let ask = |tool: &str, arguments: Value| {
            let (thread, tool) = ("t-1".to_owned(), tool.to_owned());
            let asked = Asked {
                thread,
                tool,
                arguments,
            };
            super::ask(addr, &asked)
        };
        let call = |tool: &str, arguments: Value| {
            let params = json!({"name": tool, "arguments": arguments});
            let message = json!({"id": 3, "method": "tools/call", "params": params});
            let reply =
                reply(&message, SERVER, &threads::TOOLS, threads::describe_tool, &ask).unwrap();
            assert_eq!(reply["id"], 3);
            let result = &reply["result"];
            let text = result["content"][0]["text"].as_str().unwrap().to_owned();
            (text, result["isError"].as_bool().unwrap())
        };
        assert_eq!(call(threads::LIST, Value::Null), ("for t-1".into(), false));
        assert_eq!(
            call(artifact_tools::LIST, json!({})),
            ("artifacts for t-1".into(), false)
        );
        assert_eq!(
            call(threads::READ, json!({"thread_id": "x", "before": 4})),
            ("no x before Some(4)".into(), true)
        );
        let message = json!({"thread_id": "x", "message": "Hi"});
        assert_eq!(
            call(threads::MESSAGE, message),
            (threads::STOPPING.into(), true)
        );
        assert!(call(threads::READ, json!({})).0.contains("thread_id"));
        assert!(call("rm", json!({})).1);

        // Whatever isn't a call gets no answer.
        let mut stray = TcpStream::connect(addr).unwrap();
        stray.write_all(b"POST / HTTP/1.1\r\n\r\n").unwrap();
        let mut said = Vec::new();
        let _ = stray.read_to_end(&mut said);
        assert!(said.is_empty());
    }

    #[test]
    fn tools_are_known_by_their_threads_and_artifacts_servers() {
        let tid = "01a29e50-d29e-77ce-a76b-1f9f543e08ac";
        let name = server_name(tid);
        let aname = artifacts_server_name(tid);
        assert_eq!(name, "armada_threads_543e08ac");
        assert_eq!(aname, "armada_artifacts_543e08ac");
        let tool = |name: &str, tool: &str| format!("mcp_{name}_{tool}");
        assert_eq!(
            thread_tool(&tool(&name, "read_thread")),
            Some("read_thread")
        );
        assert_eq!(
            artifact_tool(&tool(&aname, "create_artifact")),
            Some("create_artifact")
        );
        assert_eq!(
            armada_tool(&tool(&aname, "reply_artifact_comment")),
            Some("reply_artifact_comment")
        );
        assert_eq!(
            thread_tool(&tool(&aname, "create_artifact")),
            None
        );
        assert_eq!(thread_tool(&tool(&name, "run_command")), None);
        assert_eq!(
            thread_tool(&tool("armada_threads_someone", "read_thread")),
            None
        );
        assert_eq!(thread_tool(&tool("other", "read_thread")), None);
    }

    #[test]
    fn clients_find_the_tools_and_hear_nothing_back_from_notifications() {
        let ask = |_: &str, _| Err("not asked".to_owned());
        let hello =
            json!({"id": 0, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}});
        let hello =
            reply(&hello, SERVER, &threads::TOOLS, threads::describe_tool, &ask).unwrap();
        assert_eq!(hello["result"]["protocolVersion"], "2025-03-26");
        let told = json!({"method": "notifications/initialized"});
        assert_eq!(
            reply(&told, SERVER, &threads::TOOLS, threads::describe_tool, &ask),
            None
        );
        let list = reply(
            &json!({"id": "a", "method": "tools/list"}),
            SERVER,
            &threads::TOOLS,
            threads::describe_tool,
            &ask,
        )
        .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, threads::TOOLS);
        assert_eq!(tools[2]["inputSchema"]["required"][1], "message");

        // Sibling artifact MCP server advertises all five artifact tools.
        let alist = reply(
            &json!({"id": "b", "method": "tools/list"}),
            ARTIFACTS_SERVER,
            &artifact_tools::TOOLS,
            artifact_tools::describe_tool,
            &ask,
        )
        .unwrap();
        let atools = alist["result"]["tools"].as_array().unwrap();
        let anames: Vec<_> = atools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(anames, artifact_tools::TOOLS);

        let other = reply(
            &json!({"id": 1, "method": "resources/list"}),
            SERVER,
            &threads::TOOLS,
            threads::describe_tool,
            &ask,
        )
        .unwrap();
        assert_eq!(other["error"]["code"], -32601);
    }
}

//! The thread tools ([`crate::threads`]) for agents that don't run in Nanocode: an MCP server
//! over stdio, `jarvisd mcp <thread id>`, which the agent's harness starts for each session.
//! It passes every call on to the daemon that had it started, over a loopback connection.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nanocode_sync::oneshot;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::threads::{self, Call, Request, Requests};

/// What the servers are called, before what tells them apart (see [`server_name`]).
const SERVER: &str = "jarvis_threads";
/// The variable that tells the server where the daemon takes calls.
const ADDR: &str = "JARVIS_THREADS_ADDR";
/// The MCP version offered to clients that don't name one.
const VERSION: &str = "2025-06-18";
/// The longest call the daemon reads, in bytes: more than the longest message, escaped.
const CALL_LIMIT: u64 = 1024 * 1024;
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

/// What `thread`'s server is called. `agy` runs every session's in one process: it would tell
/// ones with the same name apart itself, but with other names after a restart, and the agent
/// would go on calling its tools by the old ones.
pub(crate) fn server_name(thread: &str) -> String {
    // The random end of the id.
    let digits: Vec<char> = thread.chars().filter(char::is_ascii_hexdigit).collect();
    let end: String = digits[digits.len().saturating_sub(8)..].iter().collect();
    format!("{SERVER}_{end:0>8}")
}

/// Which of the thread tools a harness calls `name`, if it is one: harnesses put the server's
/// name first, as in `mcp_jarvis_threads_b8f7acaa_read_thread`.
pub(crate) fn thread_tool(name: &str) -> Option<&str> {
    let name = name.strip_prefix("mcp_")?.strip_prefix(SERVER)?;
    let (thread, tool) = name.strip_prefix('_')?.split_once('_')?;
    let ours = thread.len() == 8 && thread.bytes().all(|b| b.is_ascii_hexdigit());
    (ours && threads::TOOLS.contains(&tool)).then_some(tool)
}

/// How harnesses start the server.
#[derive(Clone, Debug)]
pub(crate) struct ThreadServer {
    program: PathBuf,
    addr: SocketAddr,
}

impl ThreadServer {
    /// Takes the servers' calls from now on, and answers them through `requests`.
    pub(crate) fn start(requests: Requests) -> std::io::Result<Self> {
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
                let requests = Arc::clone(&requests);
                std::thread::spawn(move || answer(&stream, &requests));
            }
        });
        Ok(Self { program, addr })
    }

    /// The server for `thread`'s agent, as ACP's `mcpServers` lists it.
    pub(crate) fn for_thread(&self, thread: &str) -> Value {
        json!({
            "name": server_name(thread),
            "command": self.program,
            "args": ["mcp", thread],
            "env": [{"name": ADDR, "value": self.addr.to_string()}],
        })
    }
}

/// Answers the call that comes over `stream`.
fn answer(stream: &TcpStream, requests: &Requests) {
    let _ = stream.set_read_timeout(Some(CALL_TIMEOUT));
    let mut line = String::new();
    let read = BufReader::new(stream.take(CALL_LIMIT)).read_line(&mut line);
    // Anything else that connects is hung up on.
    let Some(asked) = read
        .ok()
        .and_then(|_| serde_json::from_str::<Asked>(&line).ok())
    else {
        return;
    };
    let answer = Call::parse(&asked.tool, asked.arguments).and_then(|call| {
        let (reply, answer) = oneshot::channel();
        requests(Request {
            caller: asked.thread,
            call,
            reply,
        });
        answer
            .blocking_recv()
            .unwrap_or_else(|_| Err(threads::STOPPING.to_owned()))
    });
    let mut stream = stream;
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
    let line = exchange().map_err(|err| format!("JARVIS can't be reached: {err}"))?;
    serde_json::from_str(&line).unwrap_or_else(|_| Err("JARVIS didn't answer".to_owned()))
}

/// Serves the thread tools to `thread`'s agent on stdin and stdout, until stdin closes.
pub fn serve_thread_tools(thread: &str) -> std::io::Result<()> {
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
        if let Some(reply) = reply(&message, &ask) {
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
    }
    Ok(())
}

/// The reply to a client's `message`, unless it's a notification.
fn reply(message: &Value, ask: &impl Fn(&str, Value) -> Answer) -> Option<Value> {
    let id = message.get("id").filter(|id| !id.is_null())?;
    let method = message.get("method")?.as_str()?;
    let param = |name: &str| message.get("params").and_then(|params| params.get(name));
    let result = match method {
        "initialize" => json!({
            "protocolVersion": param("protocolVersion").cloned().unwrap_or_else(|| VERSION.into()),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": SERVER, "version": env!("CARGO_PKG_VERSION")},
        }),
        "ping" => json!({}),
        "tools/list" => {
            let tools = threads::TOOLS.map(|name| {
                let (description, parameters) = threads::describe_tool(name);
                json!({"name": name, "description": description, "inputSchema": parameters})
            });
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
        let requests: Requests = Arc::new(|request: Request| {
            let answer = match request.call {
                Call::List => Ok(format!("for {}", request.caller)),
                Call::Read { id, before } => Err(format!("no {id} before {before:?}")),
                // Dropped, as when the daemon stops.
                Call::Message { .. } => return,
            };
            request.reply.send(answer).unwrap();
        });
        let server = ThreadServer::start(requests).unwrap();
        let listed = server.for_thread("t-1");
        assert_eq!(listed["args"], json!(["mcp", "t-1"]));
        let addr = listed["env"][0]["value"].as_str().unwrap();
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
            let reply = reply(&message, &ask).unwrap();
            assert_eq!(reply["id"], 3);
            let result = &reply["result"];
            let text = result["content"][0]["text"].as_str().unwrap().to_owned();
            (text, result["isError"].as_bool().unwrap())
        };
        assert_eq!(call(threads::LIST, Value::Null), ("for t-1".into(), false));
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
    fn tools_are_known_by_their_threads_server() {
        let name = server_name("01a29e50-d29e-77ce-a76b-1f9f543e08ac");
        assert_eq!(name, "jarvis_threads_543e08ac");
        let tool = |name: &str, tool: &str| format!("mcp_{name}_{tool}");
        assert_eq!(
            thread_tool(&tool(&name, "read_thread")),
            Some("read_thread")
        );
        assert_eq!(
            thread_tool(&tool(&server_name("t-1"), "list_threads")),
            Some("list_threads")
        );
        assert_eq!(thread_tool(&tool(&name, "run_command")), None);
        assert_eq!(
            thread_tool(&tool("jarvis_threads_someone", "read_thread")),
            None
        );
        assert_eq!(thread_tool(&tool("other", "read_thread")), None);
    }

    #[test]
    fn clients_find_the_tools_and_hear_nothing_back_from_notifications() {
        let ask = |_: &str, _| Err("not asked".to_owned());
        let hello =
            json!({"id": 0, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}});
        let hello = reply(&hello, &ask).unwrap();
        assert_eq!(hello["result"]["protocolVersion"], "2025-03-26");
        let told = json!({"method": "notifications/initialized"});
        assert_eq!(reply(&told, &ask), None);
        let list = reply(&json!({"id": "a", "method": "tools/list"}), &ask).unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, threads::TOOLS);
        assert_eq!(tools[2]["inputSchema"]["required"][1], "message");
        let other = reply(&json!({"id": 1, "method": "resources/list"}), &ask).unwrap();
        assert_eq!(other["error"]["code"], -32601);
    }
}

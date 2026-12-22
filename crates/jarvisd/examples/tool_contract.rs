//! Scratch probe: captures the first Messages API request Nanocode's Claude harness sends
//! in each JARVIS tool mode, by pointing the client at a local stand-in server.
//! Usage: cargo run -p jarvisd --example tool_contract -- <code|native|mixed|mixed-guided> <out-dir>
//! writes <mode>.head and <mode>.body (the JSON request: system blocks, tools in order).
//! `mixed-guided` adds `model_instructions`, which turns out to replace the system prompt.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

use nanocode::{ClaudeClient, ClaudeHarness, ClaudeModel, Nanocode, PromptRequest, Thinking};

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().expect("mode");
    let out = std::path::PathBuf::from(args.next().expect("out dir"));
    std::fs::create_dir_all(&out).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (out_srv, mode_srv) = (out.clone(), mode.clone());
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut head = String::new();
        let mut length = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = v.trim().parse().unwrap();
            }
            head.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        std::fs::write(out_srv.join(format!("{mode_srv}.head")), head).unwrap();
        std::fs::write(out_srv.join(format!("{mode_srv}.body")), body).unwrap();
        let reply =
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"probe"}}"#;
        let mut stream = stream;
        let _ = write!(
            stream,
            "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
            reply.len()
        );
        std::thread::sleep(std::time::Duration::from_secs(5));
    });

    let exec = nanocode_executor::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    exec.block_on(async move {
        let workspace = std::env::temp_dir().join("jarvis-tool-contract");
        std::fs::create_dir_all(&workspace).unwrap();
        let native = mode == "native";
        let client =
            ClaudeClient::with_api_key(format!("http://127.0.0.1:{port}/v1/messages"), "sk-probe");
        let mut builder = Nanocode::builder()
            .workspace(&workspace)
            .claude(ClaudeHarness::from(client).direct_tools_for(move |_| native));
        if mode == "mixed" || mode == "mixed-guided" {
            builder = builder.direct_code_tools(["Read", "Edit", "Write", "Bash"]);
        }
        if mode == "mixed-guided" {
            builder = builder.model_instructions(
                nanocode::ModelSelection::from(ClaudeModel::Opus55),
                "PROBE-INSTRUCTIONS",
            );
        }
        let runtime = builder
            .without_cua()
            .runner_management(false)
            .thinking(Thinking::Low)
            .build_async()
            .await
            .unwrap();
        let (agent, _events) = runtime
            .spawn()
            .backend::<nanocode::Claude>()
            .model(ClaudeModel::Opus55)
            .build()
            .await
            .unwrap();
        let turn = agent.prompt(PromptRequest::new("hi")).await.unwrap();
        let _ = turn.result().await;
        let _ = runtime.shutdown().await;
    });
}

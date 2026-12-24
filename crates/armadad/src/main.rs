use armada_proto::DEFAULT_DAEMON_ADDR;

fn main() {
    // Agent commands run through psh, served by this executable: when Nanocode spawns
    // `armadad psh-shell ...`, act as the shell and exit. Must run before anything else.
    #[cfg(unix)]
    {
        if let Some(code) =
            nanocode_psh::serve_if_requested(|arguments| psh::run_with(arguments, &[]))
        {
            std::process::exit(i32::from(code != std::process::ExitCode::SUCCESS));
        }
    }

    // An agent's harness started it for the tools that reach the other threads or artifacts.
    let mut arguments = std::env::args().skip(1);
    if arguments.next().as_deref() == Some("mcp") {
        let Some(first) = arguments.next() else {
            eprintln!("usage: armadad mcp [artifacts] <thread id>");
            std::process::exit(2);
        };
        let result = if first == "artifacts" {
            let Some(thread) = arguments.next() else {
                eprintln!("usage: armadad mcp artifacts <thread id>");
                std::process::exit(2);
            };
            armadad::serve_artifact_tools(&thread)
        } else {
            armadad::serve_thread_tools(&first)
        };
        if let Err(err) = result {
            eprintln!("armadad mcp: {err}");
            std::process::exit(1);
        }
        return;
    }

    #[cfg(unix)]
    {
        let chosen = nanocode_psh::shell().map(nanocode_home::shell::choose);
        if !matches!(chosen, Ok(Ok(()))) || nanocode_psh_embedded::embed().is_err() {
            eprintln!("armadad: failed to make psh the shell: {chosen:?}");
            std::process::exit(1);
        }
    }

    let addr = std::env::var("ARMADA_ADDR").unwrap_or_else(|_| DEFAULT_DAEMON_ADDR.to_owned());
    if let Err(err) = armadad::run_daemon(&addr, armadad::default_home()) {
        eprintln!("armadad error: {err}");
        std::process::exit(1);
    }
}

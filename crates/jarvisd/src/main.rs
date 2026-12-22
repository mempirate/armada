use jarvis_proto::DEFAULT_DAEMON_ADDR;

fn main() {
    // Agent commands run through psh, served by this executable: when Nanocode spawns
    // `jarvisd psh-shell ...`, act as the shell and exit. Must run before anything else.
    #[cfg(unix)]
    {
        if let Some(code) =
            nanocode_psh::serve_if_requested(|arguments| psh::run_with(arguments, &[]))
        {
            std::process::exit(i32::from(code != std::process::ExitCode::SUCCESS));
        }
        let chosen = nanocode_psh::shell().map(nanocode_home::shell::choose);
        if !matches!(chosen, Ok(Ok(()))) || nanocode_psh_embedded::embed().is_err() {
            eprintln!("jarvisd: failed to make psh the shell: {chosen:?}");
            std::process::exit(1);
        }
    }

    let addr = std::env::var("JARVIS_ADDR").unwrap_or_else(|_| DEFAULT_DAEMON_ADDR.to_owned());
    if let Err(err) = jarvisd::run_daemon(&addr, jarvisd::default_home()) {
        eprintln!("jarvisd error: {err}");
        std::process::exit(1);
    }
}

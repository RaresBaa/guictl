mod cli;
mod commands;
mod guide;
mod mcp;
mod output;
mod platform;
#[cfg(all(target_os = "linux", not(guictl_stub)))]
mod sandbox;

use clap::Parser;

fn main() {
    let cli = cli::Cli::parse();
    let pretty = cli.pretty;
    // Prose for an agent to read, so it's printed as is rather than as JSON.
    if matches!(cli.command, cli::Command::Guide) {
        print!("{}", guide::text());
        return;
    }
    #[cfg(all(windows, not(guictl_stub)))]
    {
        use platform::os::elevate;
        let elevated = if let Some(base) = &cli.elevated_output {
            elevate::attach(base, cli.elevated_cwd.as_deref()).map(|()| None)
        } else if cli.elevate {
            elevate::relaunch(&cli.command).map(Some)
        } else {
            Ok(None)
        };
        match elevated {
            Ok(None) => {}
            Ok(Some(code)) => std::process::exit(code),
            Err(err) => {
                output::print_err(&err, pretty);
                std::process::exit(err.exit_code);
            }
        }
    }
    // `sandbox` itself and the guide run here; everything else is sent to
    // the sandbox's server.
    if let Some(selected) = &cli.sandbox
        && !matches!(cli.command, cli::Command::Sandbox(_))
    {
        #[cfg(all(target_os = "linux", not(guictl_stub)))]
        std::process::exit(sandbox::forward(cli.command, selected.as_deref(), pretty));
        #[cfg(not(all(target_os = "linux", not(guictl_stub))))]
        let _ = selected;
        #[cfg(not(all(target_os = "linux", not(guictl_stub))))]
        {
            let err = output::CmdError::unsupported("the sandbox is only available on Linux with KDE Plasma");
            output::print_err(&err, pretty);
            std::process::exit(err.exit_code);
        }
    }
    // On Plasma, idle time is only known to a tracker that has been running
    // since before it's asked for, so the first command of a session starts
    // it. The tracker itself and the sandbox's server don't.
    #[cfg(all(target_os = "linux", not(guictl_stub)))]
    if !matches!(
        cli.command,
        cli::Command::System(cli::SystemCmd::IdleTracker) | cli::Command::Sandbox(cli::SandboxCmd::Serve { .. })
    ) {
        platform::os::idle::ensure_tracker();
    }
    let outcome = match cli.command {
        cli::Command::Sandbox(cmd) => commands::sandbox(cmd, cli.sandbox.flatten().as_deref()),
        command => commands::dispatch(command),
    };
    match outcome {
        Ok(value) => {
            output::print_ok(value, pretty);
        }
        Err(err) => {
            output::print_err(&err, pretty);
            std::process::exit(err.exit_code);
        }
    }
}

mod cli;
mod commands;
mod support;

#[cfg(test)]
mod test_support;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use limina_ipc::Command;

use cli::{Cli, CommandLine, FocusCommand, LeaseCommand, ToggleAction};
use commands::{
    diag, discover, focus, layout, lease, network, pair, reset, settings, setup, status, topology,
};
use support::{fail, fail_for, resolve_socket, send_and_print, send_reply, send_to_socket};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        CommandLine::Setup => setup::run_setup(),
        CommandLine::Reset {
            yes,
            keep_identity,
            config_dir,
        } => reset::reset_command(config_dir, yes, keep_identity),
        CommandLine::Discover {
            timeout_secs,
            timeout,
            interface,
            exclude_interface,
            target,
            json,
        } => {
            let timeout = discover::effective_timeout(timeout_secs, timeout);
            match discover::discover_peers(timeout, interface, exclude_interface, target, json)
                .await
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => fail_for(json, err),
            }
        }
        CommandLine::Diag { json } => {
            let socket = resolve_socket(cli.control_socket).ok();
            diag::diag_command(socket.as_deref(), json)
        }
        command => run_control(cli.control_socket, command).await,
    }
}

async fn run_control(control_socket: Option<PathBuf>, command: CommandLine) -> ExitCode {
    let command = match command {
        CommandLine::Layout {
            revision,
            edge,
            yes,
        } => {
            let command = match layout::layout_command(revision, &edge) {
                Ok(command) => command,
                Err(err) => return fail(err),
            };
            if let Err(err) = support::require_confirmation(
                "Replace",
                "the active layout",
                "This overwrites the current layout graph with the supplied edges.",
                yes,
            ) {
                return fail(err);
            }
            return send_to_socket(control_socket, &command);
        }
        CommandLine::Shutdown { yes, json } => {
            if let Err(err) = support::require_confirmation(
                "Shut down Limina",
                "on this device",
                "This stops capture and exits the service.",
                yes,
            ) {
                return fail_for(json, err);
            }
            let socket = match resolve_socket(control_socket) {
                Ok(socket) => socket,
                Err(err) => return fail_for(json, err),
            };
            return send_reply(&socket, &Command::Shutdown, json);
        }
        command => command,
    };
    let socket = match resolve_socket(control_socket) {
        Ok(socket) => socket,
        Err(err) => return fail_for(command.json_requested(), err),
    };
    match command {
        CommandLine::Status { json, verbose } => status::status_command(&socket, json, verbose),
        CommandLine::Peers { json } => status::peers_command(&socket, json),
        CommandLine::Topology { action } => topology::topology_command(&socket, action),
        CommandLine::Network { action } => network::network_command(&socket, action),
        CommandLine::Pair {
            action,
            connect,
            code,
            name,
        } => pair::pair_command(&socket, action, connect, code, name).await,
        CommandLine::Focus { action, json } => {
            let json = json
                || match &action {
                    Some(FocusCommand::Status { json }) | Some(FocusCommand::Claim { json }) => {
                        *json
                    }
                    None => false,
                };
            match action {
                Some(FocusCommand::Status { .. }) => focus::focus_status(&socket, json),
                Some(FocusCommand::Claim { .. }) | None => {
                    send_reply(&socket, &Command::TakeFocus, json)
                }
            }
        }
        CommandLine::Lease {
            action: LeaseCommand::Status { json },
        } => lease::lease_status(&socket, json),
        CommandLine::Name { action } => settings::name_command(&socket, action),
        CommandLine::Conflict { action } => settings::conflict_command(&socket, action),
        CommandLine::Emergency { action } => settings::emergency_command(&socket, action),
        CommandLine::Watchdog { action } => settings::watchdog_command(&socket, action),
        CommandLine::Tuning { action } => settings::tuning_command(&socket, action),
        CommandLine::Reconnect { json } => send_reply(&socket, &Command::Reconnect, json),
        CommandLine::Operate {
            peer,
            release,
            json,
        } => support::operate_command(&socket, peer.as_deref(), release, json),
        CommandLine::Capture { action, json } => send_reply(
            &socket,
            &Command::Capture {
                enabled: matches!(action, ToggleAction::On),
            },
            json,
        ),
        CommandLine::Suspend => {
            eprintln!("warning: `suspend` is deprecated; use `capture off`");
            send_and_print(&socket, &Command::Capture { enabled: false })
        }
        CommandLine::Resume => {
            eprintln!("warning: `resume` is deprecated; use `capture on`");
            send_and_print(&socket, &Command::Capture { enabled: true })
        }
        CommandLine::Away { json } => send_reply(&socket, &Command::Away, json),
        CommandLine::ResumeNetwork { json } => send_reply(&socket, &Command::ResumeNetwork, json),
        CommandLine::RemoteUnlock {
            action,
            keep_after_unlock,
            grace_ms,
            json,
        } => settings::update_remote_unlock(
            &socket,
            matches!(action, ToggleAction::On),
            keep_after_unlock,
            grace_ms,
            json,
        ),
        CommandLine::AdminWindows { action, json } => {
            settings::update_admin_windows(&socket, matches!(action, ToggleAction::On), json)
        }
        CommandLine::RemoteSas { action, json } => {
            settings::update_remote_sas(&socket, matches!(action, ToggleAction::On), json)
        }
        CommandLine::VisualCues { action, json } => {
            settings::update_visual_cues(&socket, matches!(action, ToggleAction::On), json)
        }
        CommandLine::Block { action } => settings::block_command(&socket, action),
        CommandLine::Suppress { action, json } => {
            settings::update_suppress(&socket, matches!(action, ToggleAction::On), json)
        }
        CommandLine::SuppressShortcut { action } => {
            settings::suppress_shortcut_command(&socket, action)
        }
        CommandLine::Diag { json } => diag::diag_command(Some(&socket), json),
        CommandLine::Edge { side, along } => topology::edge_command(&socket, side, along),
        CommandLine::Layout { .. }
        | CommandLine::Shutdown { .. }
        | CommandLine::Discover { .. }
        | CommandLine::Setup
        | CommandLine::Reset { .. } => {
            unreachable!("commands without a control socket are handled before dispatch")
        }
    }
}

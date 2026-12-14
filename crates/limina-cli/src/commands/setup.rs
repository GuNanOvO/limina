use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, ExitCode, Stdio};

use crate::support::fail;

const SETUP_SCRIPT: &str = "/usr/bin/limina-setup";
const DIRECT_ARGV: &[&str] = &[];
const SUDO_ARGV: &[&str] = &[SETUP_SCRIPT];

pub(crate) fn run_setup() -> ExitCode {
    let euid = match current_effective_uid() {
        Ok(euid) => euid,
        Err(err) => return fail(err),
    };
    if !Path::new(SETUP_SCRIPT).is_file() {
        return fail(format!(
            "{SETUP_SCRIPT} not found; install Limina or run packaging/install.sh"
        ));
    }
    if euid != 0 {
        if find_program("sudo").is_none() {
            return fail("sudo not found; run /usr/bin/limina-setup as root");
        }
        if !std::io::stdin().is_terminal() {
            return fail(
                "setup needs an interactive terminal for sudo; run `sudo /usr/bin/limina-setup`",
            );
        }
    }
    let (program, args) = setup_argv(euid);
    let mut command = ProcessCommand::new(program);
    command
        .args(args)
        .env_remove("SUDO_ASKPASS")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    match command.status() {
        Ok(status) if status.success() => ExitCode::SUCCESS,
        Ok(status) => fail(format!("setup failed ({status})")),
        Err(err) => fail(format!("could not run {program}: {err}")),
    }
}

fn setup_argv(euid: u32) -> (&'static str, &'static [&'static str]) {
    if euid == 0 {
        (SETUP_SCRIPT, DIRECT_ARGV)
    } else {
        ("sudo", SUDO_ARGV)
    }
}

fn current_effective_uid() -> Result<u32, String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|err| format!("cannot determine effective uid: {err}"))?;
    effective_uid_from_proc_status(&status)
        .ok_or_else(|| "cannot determine effective uid from /proc/self/status".to_owned())
}

fn effective_uid_from_proc_status(text: &str) -> Option<u32> {
    text.lines().find_map(|line| {
        let fields = line.strip_prefix("Uid:")?;
        fields.split_whitespace().nth(1)?.parse().ok()
    })
}

fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_command_selection_depends_on_euid() {
        let (program, args) = setup_argv(0);
        assert_eq!(program, SETUP_SCRIPT);
        assert!(args.is_empty());
        let (program, args) = setup_argv(1000);
        assert_eq!(program, "sudo");
        assert_eq!(args, &[SETUP_SCRIPT]);
    }

    #[test]
    fn effective_uid_is_read_from_proc_status() {
        let sample = "Name:\tlimina\nUid:\t1000\t1001\t1001\t1001\n";
        assert_eq!(effective_uid_from_proc_status(sample), Some(1001));
        assert_eq!(effective_uid_from_proc_status("Uid:\n"), None);
        assert_eq!(effective_uid_from_proc_status("Name: limina\n"), None);
    }
}

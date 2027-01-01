//! Tests of `koshi autostart` against a stand-in system.
//!
//! No test runs a system command: each one gives its own command function,
//! which answers from a model of systemd, launchd or the Task Scheduler. Each
//! registration file goes under a temporary folder.

use base64::Engine as _;
use tempfile::TempDir;

use super::*;

/// The model of the system that the commands of one test reach.
#[derive(Default)]
struct StandInSystem {
    /// Whether the unit is enabled.
    is_enabled: bool,
    /// Whether lingering is on.
    is_lingering: bool,
    /// Whether the account lingers with no login session.
    is_logged_out: bool,
    /// Whether launchd holds the job.
    is_job_loaded: bool,
    /// Whether launchd has the job turned off.
    is_job_disabled: bool,
    /// The XML of the registered task.
    task_xml: Option<String>,
    /// Whether the Task Scheduler refuses a change with no administrator.
    needs_administrator: bool,
    /// A command line that fails, matched as a substring.
    failing_command: Option<&'static str>,
    /// Every command that ran, one line each.
    ran_commands: Vec<String>,
}

impl StandInSystem {
    /// Answer one command, as the system it stands for does. `host` names the
    /// files the system reads.
    fn answer(
        &mut self,
        host: &AutostartHost,
        program: &str,
        arguments: &[&str],
    ) -> io::Result<CommandOutput> {
        let command_line = format!("{program} {}", arguments.join(" "));
        if program == "powershell" {
            return Ok(self.answer_script(&decode_script(arguments[arguments.len() - 1])));
        }
        self.ran_commands.push(command_line.clone());
        if self
            .failing_command
            .is_some_and(|failing| command_line.contains(failing))
        {
            return Ok(build_command_output(
                1,
                "",
                "refused by the stand-in system",
            ));
        }
        let registration_text = load_registration_file(host).expect("the file reads");
        Ok(match (program, arguments) {
            ("systemctl", ["--user", "show", ..]) => {
                let systemd_show_text = match &registration_text {
                    Some(text) => {
                        let program_path = text
                            .lines()
                            .find_map(|line| line.strip_prefix("ExecStart=:\""))
                            .and_then(|rest| rest.split_once('"'))
                            .map_or("", |(path, _)| path);
                        let file_state = if self.is_enabled {
                            "enabled"
                        } else {
                            "disabled"
                        };
                        format!(
                            "LoadState=loaded\nUnitFileState={file_state}\nExecStart={{ \
                             path={program_path} ; argv[]={program_path} serve-router ; }}\n"
                        )
                    }
                    None => "LoadState=not-found\nUnitFileState=\n".to_string(),
                };
                build_command_output(0, &systemd_show_text, "")
            }
            ("systemctl", ["--user", "enable", ..]) => {
                self.is_enabled = true;
                build_command_output(0, "", "")
            }
            ("systemctl", ["--user", "disable", ..]) => {
                self.is_enabled = false;
                build_command_output(0, "", "")
            }
            ("loginctl", ["show-user", _, "--property=State", ..]) => {
                let login_state = if self.is_logged_out {
                    "lingering\n"
                } else {
                    "active\n"
                };
                build_command_output(0, login_state, "")
            }
            ("loginctl", ["show-user", ..]) => {
                build_command_output(0, if self.is_lingering { "yes\n" } else { "no\n" }, "")
            }
            ("loginctl", ["enable-linger"]) => {
                self.is_lingering = true;
                build_command_output(0, "", "")
            }
            ("loginctl", ["disable-linger"]) => {
                self.is_lingering = false;
                build_command_output(0, "", "")
            }
            ("plutil", _) => {
                let program_path = registration_text
                    .as_deref()
                    .and_then(|text| text.split_once("<array>\n<string>"))
                    .and_then(|(_, rest)| rest.split_once("</string>"))
                    .map_or("", |(path, _)| path);
                build_command_output(0, &format!("{program_path}\n"), "")
            }
            ("launchctl", ["print-disabled", ..]) => {
                let line = if self.is_job_disabled {
                    format!("\t\t\"{LAUNCH_AGENT_LABEL}\" => disabled\n")
                } else {
                    String::new()
                };
                build_command_output(0, &format!("disabled services = {{\n{line}}}\n"), "")
            }
            ("launchctl", ["print", ..]) => {
                build_command_output(if self.is_job_loaded { 0 } else { 113 }, "", "")
            }
            ("launchctl", ["bootstrap", ..]) => {
                self.is_job_loaded = true;
                build_command_output(0, "", "")
            }
            _ => build_command_output(0, "", ""),
        })
    }

    /// Answer one Task Scheduler script, or the script that runs one as an
    /// administrator.
    fn answer_script(&mut self, script: &str) -> CommandOutput {
        if let Some((_, rest)) = script.split_once("'-EncodedCommand','") {
            let elevated_script = decode_script(rest.split_once('\'').expect("one value").0);
            self.ran_commands.push("as administrator".to_string());
            self.needs_administrator = false;
            return self.answer_script(&elevated_script);
        }
        let operation = ["RegisterTask", "DeleteTask", ".Xml"]
            .into_iter()
            .find(|operation| script.contains(operation))
            .expect("a known script");
        self.ran_commands.push(operation.to_string());
        if operation == ".Xml" {
            return match &self.task_xml {
                Some(task_xml) => build_command_output(0, task_xml, ""),
                None => build_command_output(TASK_MISSING_EXIT_CODE, "", "no task"),
            };
        }
        if self.needs_administrator {
            return build_command_output(TASK_DENIED_EXIT_CODE, "", "Access is denied.");
        }
        match operation {
            "RegisterTask" => {
                let (_, rest) = script.split_once("$xml=@'\n").expect("the XML");
                let task_xml = rest.split_once("'@\n").expect("the end of the XML").0;
                self.task_xml = Some(task_xml.to_string());
            }
            "DeleteTask" => self.task_xml = None,
            _ => {}
        }
        build_command_output(0, "", "")
    }
}

/// A command that ended with `exit_code`.
fn build_command_output(exit_code: i32, stdout: &str, stderr: &str) -> CommandOutput {
    CommandOutput {
        exit_code: Some(exit_code),
        stdout: stdout.to_string(),
        stderr: stderr.to_string(),
    }
}

/// The script of one `-EncodedCommand` value.
fn decode_script(encoded_script: &str) -> String {
    let script_bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded_script)
        .expect("base64");
    let units: Vec<u16> = script_bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16(&units).expect("UTF-16")
}

/// A machine of `init_system` whose folders are under `root_directory`.
fn build_host(init_system: InitSystem, root_directory: &Path) -> AutostartHost {
    AutostartHost {
        init_system,
        home_directory: root_directory.join("home"),
        data_directory: root_directory.join("data"),
        runtime_directory: PathBuf::from("/tmp/koshi-1000"),
        program_path: PathBuf::from("/usr/bin/koshi"),
        user_id: 1000,
        account_name: "HOST\\user".to_string(),
        router_variables: vec![("PATH".to_string(), "/usr/bin:/bin".into())],
    }
}

/// Run `on` with a yes to the question and remote access on, and give what it
/// printed.
fn run_on(host: &AutostartHost, system: &mut StandInSystem) -> (Result<(), String>, Vec<String>) {
    let mut printed = Vec::new();
    let outcome = turn_on(
        host,
        &mut |program, arguments| system.answer(host, program, arguments),
        false,
        |_| Some(true),
        true,
        &mut |line| printed.push(line.to_string()),
    );
    (outcome, printed)
}

/// Run `off` and give what it printed.
fn run_off(host: &AutostartHost, system: &mut StandInSystem) -> (Result<(), String>, Vec<String>) {
    let mut printed = Vec::new();
    let outcome = turn_off(
        host,
        &mut |program, arguments| system.answer(host, program, arguments),
        &mut |line| printed.push(line.to_string()),
    );
    (outcome, printed)
}

/// What `status` prints.
fn run_status(host: &AutostartHost, system: &mut StandInSystem) -> String {
    let autostart_state = read_autostart_state(host, &mut |program, arguments| {
        system.answer(host, program, arguments)
    })
    .expect("the system answers");
    render_status(host, &autostart_state)
}

#[test]
fn systemd_on_off_and_status_each_twice() {
    let root_directory = TempDir::new().expect("a temporary folder");
    let host = build_host(InitSystem::Systemd, root_directory.path());
    let mut system = StandInSystem::default();
    let off_status =
        "koshi does not start with this machine. Run `koshi autostart on` to turn it on.";
    assert_eq!(run_status(&host, &mut system), off_status);
    assert_eq!(run_status(&host, &mut system), off_status);

    let (first_outcome, first_printed) = run_on(&host, &mut system);
    let written_unit = load_registration_file(&host).expect("the unit reads");
    let (second_outcome, second_printed) = run_on(&host, &mut system);

    assert_eq!(first_outcome, Ok(()));
    assert_eq!(
        first_printed,
        ["koshi now starts with this machine, before anyone logs in."]
    );
    assert_eq!(second_outcome, Ok(()));
    assert_eq!(
        second_printed,
        ["koshi already starts with this machine. Nothing changed."]
    );
    assert_eq!(load_registration_file(&host), Ok(written_unit.clone()));
    let unit_path = find_registration_file_path(&host).expect("a unit path");
    assert_eq!(
        written_unit,
        Some(format!(
            "# Written by `koshi autostart on`. `koshi autostart off` removes it.\n\
             [Unit]\nDescription=koshi router\nX-KoshiStartedLingering=yes\n\n\
             [Service]\n\
             ExecStart=:\"/usr/bin/koshi\" \"serve-router\" \"--runtime-dir\" \
             \"/tmp/koshi-1000\" \"--wait-for-lock\" \"--autostart\" \"--registration-file\" \
             {}\n\
             Environment=\"PATH=/usr/bin:/bin\"\n\
             KillMode=process\nOOMPolicy=continue\nRestart=on-failure\n\
             RestartForceExitStatus=SIGHUP SIGINT SIGTERM SIGPIPE\n\n\
             [Install]\nWantedBy=default.target\n",
            quote_systemd_word(&unit_path.to_string_lossy())
        ))
    );
    assert_eq!(
        run_status(&host, &mut system),
        "koshi starts with this machine, before anyone logs in.\nprogram: /usr/bin/koshi"
    );

    let (first_off, first_off_printed) = run_off(&host, &mut system);
    let (second_off, second_off_printed) = run_off(&host, &mut system);

    assert_eq!(first_off, Ok(()));
    assert_eq!(
        first_off_printed,
        [
            "koshi no longer starts with this machine. Running sessions keep running.",
            "Lingering is off again: a router that started with this machine ends when you log \
             out, and its sessions end with it.",
        ]
    );
    assert!(!system.is_lingering);
    assert_eq!(second_off, Ok(()));
    assert_eq!(
        second_off_printed,
        ["koshi is not registered to start with this machine. Nothing changed."]
    );
    // No command stops a router or a session.
    assert_eq!(
        system
            .ran_commands
            .iter()
            .filter(|command| command.contains(" stop ") || command.contains("--now"))
            .count(),
        0
    );
}

#[test]
fn systemd_lingering_that_was_on_before_stays_on_after_off() {
    let root_directory = TempDir::new().expect("a temporary folder");
    let host = build_host(InitSystem::Systemd, root_directory.path());
    let mut system = StandInSystem {
        is_lingering: true,
        ..StandInSystem::default()
    };

    assert_eq!(run_on(&host, &mut system).0, Ok(()));
    let (off_outcome, off_printed) = run_off(&host, &mut system);

    assert_eq!(off_outcome, Ok(()));
    assert_eq!(
        off_printed,
        [
            "koshi no longer starts with this machine. Running sessions keep running.",
            "Lingering stays on for your account: koshi did not turn it on. `loginctl \
             disable-linger` turns it off.",
        ]
    );
    assert!(system.is_lingering);
}

#[test]
fn systemd_off_with_nobody_logged_in_leaves_lingering_on_and_names_the_command() {
    let root_directory = TempDir::new().expect("a temporary folder");
    let host = build_host(InitSystem::Systemd, root_directory.path());
    let mut system = StandInSystem {
        is_logged_out: true,
        ..StandInSystem::default()
    };

    assert_eq!(run_on(&host, &mut system).0, Ok(()));
    let (off_outcome, off_printed) = run_off(&host, &mut system);

    assert_eq!(off_outcome, Ok(()));
    assert_eq!(
        off_printed,
        [
            "koshi no longer starts with this machine. Running sessions keep running.",
            "Lingering stays on for your account: you are not logged in on this machine, and \
             turning it off now ends the running sessions. `loginctl disable-linger` turns it off.",
        ]
    );
    assert!(system.is_lingering);
    assert_eq!(load_registration_file(&host), Ok(None));
}

#[test]
fn systemd_a_second_on_keeps_the_note_that_koshi_turned_lingering_on() {
    let root_directory = TempDir::new().expect("a temporary folder");
    let mut host = build_host(InitSystem::Systemd, root_directory.path());
    let mut system = StandInSystem::default();
    assert_eq!(run_on(&host, &mut system).0, Ok(()));

    host.program_path = PathBuf::from("/opt/koshi/bin/koshi");
    assert_eq!(run_on(&host, &mut system).0, Ok(()));
    assert_eq!(run_off(&host, &mut system).0, Ok(()));

    assert!(!system.is_lingering);
}

#[test]
fn systemd_refused_lingering_leaves_a_unit_that_status_names() {
    let root_directory = TempDir::new().expect("a temporary folder");
    let host = build_host(InitSystem::Systemd, root_directory.path());
    let mut system = StandInSystem {
        failing_command: Some("enable-linger"),
        ..StandInSystem::default()
    };

    let (outcome, _) = run_on(&host, &mut system);

    assert_eq!(
        outcome,
        Err(
            "koshi starts when you log in, and not before: `loginctl enable-linger` failed: \
             refused by the stand-in system"
                .to_string()
        )
    );
    let unit_text = load_registration_file(&host)
        .expect("the unit reads")
        .expect("the unit stays");
    assert!(!unit_text.contains(LINGERING_MARK_LINE));
    assert_eq!(
        run_status(&host, &mut system),
        "koshi starts when you log in, and not before: lingering is off for your account.\n\
         program: /usr/bin/koshi\nRun `koshi autostart on` to turn it on."
    );
}

#[test]
fn systemd_a_refused_unit_is_half_registered_and_off_removes_it() {
    let root_directory = TempDir::new().expect("a temporary folder");
    let host = build_host(InitSystem::Systemd, root_directory.path());
    let mut system = StandInSystem {
        failing_command: Some("enable koshi"),
        ..StandInSystem::default()
    };

    let (outcome, _) = run_on(&host, &mut system);

    let unit_path = find_registration_file_path(&host).expect("a unit path");
    assert_eq!(
        outcome,
        Err(format!(
            "`systemctl --user enable koshi-router.service` failed: refused by the stand-in \
             system. {} stays written",
            unit_path.display()
        ))
    );
    assert!(!system.is_lingering);
    assert_eq!(
        run_status(&host, &mut system),
        "koshi is registered in part: koshi-router.service is not enabled.\n\
         program: /usr/bin/koshi\nRun `koshi autostart on` to finish, or `koshi autostart off` \
         to remove it."
    );

    assert_eq!(run_off(&host, &mut system).0, Ok(()));
    assert_eq!(load_registration_file(&host), Ok(None));
}

#[test]
fn a_system_that_cannot_be_asked_is_an_error_and_changes_nothing() {
    let root_directory = TempDir::new().expect("a temporary folder");
    let host = build_host(InitSystem::Systemd, root_directory.path());
    let mut system = StandInSystem {
        failing_command: Some(" show "),
        ..StandInSystem::default()
    };

    let (outcome, printed) = run_on(&host, &mut system);

    assert_eq!(
        outcome,
        Err("`systemctl --user show koshi-router.service \
             --property=LoadState,UnitFileState,ExecStart` failed: refused by the stand-in system"
            .to_string())
    );
    assert_eq!(printed, Vec::<String>::new());
    assert_eq!(load_registration_file(&host), Ok(None));
}

#[test]
fn on_with_no_terminal_or_a_no_changes_nothing() {
    let root_directory = TempDir::new().expect("a temporary folder");
    let host = build_host(InitSystem::Launchd, root_directory.path());
    let mut system = StandInSystem::default();
    let question = "`koshi autostart on` adds a LaunchAgent to ~/Library/LaunchAgents for \
                    /usr/bin/koshi.\nkoshi then starts when you log in.";

    let mut printed = Vec::new();
    let with_no_terminal = turn_on(
        &host,
        &mut |program, arguments| system.answer(&host, program, arguments),
        false,
        |asked| {
            assert_eq!(asked, format!("{question}\nTurn it on? [Y/n] "));
            None
        },
        true,
        &mut |line| printed.push(line.to_string()),
    );
    let with_a_no = turn_on(
        &host,
        &mut |program, arguments| system.answer(&host, program, arguments),
        false,
        |_| Some(false),
        true,
        &mut |line| printed.push(line.to_string()),
    );

    assert_eq!(
        with_no_terminal,
        Err(format!(
            "{question}\nkoshi changed nothing: there is no terminal to ask in. Run `koshi \
             autostart on --yes` to turn it on"
        ))
    );
    assert_eq!(with_a_no, Ok(()));
    assert_eq!(printed, ["koshi changed nothing."]);
    assert_eq!(load_registration_file(&host), Ok(None));
}

#[test]
fn launchd_on_off_and_status_each_twice_stop_no_job() {
    let root_directory = TempDir::new().expect("a temporary folder");
    let host = build_host(InitSystem::Launchd, root_directory.path());
    let mut system = StandInSystem::default();
    let mut printed = Vec::new();

    let first_outcome = turn_on(
        &host,
        &mut |program, arguments| system.answer(&host, program, arguments),
        true,
        |_| panic!("--yes asks nothing"),
        false,
        &mut |line| printed.push(line.to_string()),
    );
    let plist_text = load_registration_file(&host)
        .expect("the plist reads")
        .expect("a plist");
    let (second_outcome, second_printed) = run_on(&host, &mut system);

    assert_eq!(first_outcome, Ok(()));
    assert_eq!(
        printed[1..],
        [
            "koshi now starts when you log in.".to_string(),
            LOGIN_NOTE.to_string(),
            REMOTE_OFF_NOTE.to_string(),
        ]
    );
    assert_eq!(second_outcome, Ok(()));
    assert_eq!(
        second_printed,
        [
            "koshi already starts when you log in. Nothing changed.",
            LOGIN_NOTE
        ]
    );
    for expected_part in [
        "<key>Label</key>\n<string>io.github.gohyuhan.koshi.router</string>\n",
        "<array>\n<string>/usr/bin/koshi</string>\n<string>serve-router</string>\n",
        "<key>KeepAlive</key>\n<dict>\n<key>SuccessfulExit</key>\n<false/>\n</dict>\n",
        "<key>AbandonProcessGroup</key>\n<true/>\n",
        "<key>ProcessType</key>\n<string>Interactive</string>\n",
        "<key>PATH</key>\n<string>/usr/bin:/bin</string>\n",
    ] {
        assert!(plist_text.contains(expected_part), "{expected_part}");
    }
    let on_status = format!("koshi starts when you log in.\nprogram: /usr/bin/koshi\n{LOGIN_NOTE}");
    assert_eq!(run_status(&host, &mut system), on_status);
    assert_eq!(run_status(&host, &mut system), on_status);

    assert_eq!(run_off(&host, &mut system).0, Ok(()));
    assert_eq!(
        run_off(&host, &mut system).1,
        ["koshi is not registered to start with this machine. Nothing changed."]
    );
    assert!(system.is_job_loaded);
    assert!(!system
        .ran_commands
        .iter()
        .any(|command| command.contains("bootout") || command.contains("kickstart -k")));
}

#[test]
fn launchd_a_moved_program_waits_for_the_next_login_while_the_job_is_loaded() {
    let root_directory = TempDir::new().expect("a temporary folder");
    let mut host = build_host(InitSystem::Launchd, root_directory.path());
    let mut system = StandInSystem::default();
    assert_eq!(run_on(&host, &mut system).0, Ok(()));

    host.program_path = PathBuf::from("/opt/koshi/bin/koshi");
    let (outcome, printed) = run_on(&host, &mut system);

    assert_eq!(outcome, Ok(()));
    assert_eq!(
        printed[..2],
        [
            "The new program starts at your next login.",
            "koshi now starts when you log in."
        ]
    );
    assert!(!system
        .ran_commands
        .iter()
        .any(|command| command.contains("bootout")));
}

#[test]
fn launchd_a_job_that_macos_turned_off_is_half_registered() {
    let root_directory = TempDir::new().expect("a temporary folder");
    let host = build_host(InitSystem::Launchd, root_directory.path());
    let mut system = StandInSystem::default();
    assert_eq!(run_on(&host, &mut system).0, Ok(()));

    system.is_job_disabled = true;

    assert_eq!(
        run_status(&host, &mut system),
        "koshi is registered in part: macOS has the item turned off.\nprogram: /usr/bin/koshi\n\
         Run `koshi autostart on` to finish, or `koshi autostart off` to remove it."
    );
}

#[test]
fn launchd_a_refused_load_keeps_the_plist_for_the_next_login() {
    let root_directory = TempDir::new().expect("a temporary folder");
    let host = build_host(InitSystem::Launchd, root_directory.path());
    let mut system = StandInSystem {
        failing_command: Some("bootstrap"),
        ..StandInSystem::default()
    };

    let (outcome, _) = run_on(&host, &mut system);

    let plist_path = find_registration_file_path(&host).expect("a plist path");
    assert_eq!(
        outcome,
        Err(format!(
            "`launchctl bootstrap gui/1000 {path}` failed: refused by the stand-in system. \
             {path} stays written, and koshi starts at your next login",
            path = plist_path.display()
        ))
    );
    assert!(plist_path.is_file());
}

#[test]
fn a_task_that_needs_an_administrator_asks_for_one_on_on_and_on_off() {
    let root_directory = TempDir::new().expect("a temporary folder");
    let host = build_host(InitSystem::TaskScheduler, root_directory.path());
    let mut system = StandInSystem {
        needs_administrator: true,
        ..StandInSystem::default()
    };
    let refusal_text = "Windows refused this without an administrator: Access is denied.\n\
                        koshi asks for the administrator now.";

    let (on_outcome, on_printed) = run_on(&host, &mut system);
    assert_eq!(on_outcome, Ok(()));
    assert_eq!(
        on_printed,
        [
            refusal_text,
            "koshi now starts when you log in.",
            LOGIN_NOTE
        ]
    );
    assert_eq!(
        system.ran_commands,
        [
            ".Xml",
            "RegisterTask",
            "as administrator",
            "RegisterTask",
            ".Xml"
        ]
    );

    system.needs_administrator = true;
    let (off_outcome, off_printed) = run_off(&host, &mut system);
    assert_eq!(off_outcome, Ok(()));
    assert_eq!(
        off_printed,
        [
            refusal_text,
            "koshi no longer starts with this machine. Running sessions keep running."
        ]
    );
    assert_eq!(system.task_xml, None);
    assert_eq!(load_registration_file(&host), Ok(None));
}

#[test]
fn the_task_runs_koshi_with_no_window_and_no_time_limit() {
    let root_directory = TempDir::new().expect("a temporary folder");
    let mut host = build_host(InitSystem::TaskScheduler, root_directory.path());
    host.program_path = PathBuf::from("C:\\Program Files\\A & B\\koshi.exe");
    host.runtime_directory = PathBuf::from("C:\\run\\");
    let mut system = StandInSystem::default();

    assert_eq!(run_on(&host, &mut system).0, Ok(()));

    let task_xml = system.task_xml.clone().expect("a task");
    for expected_part in [
        "<LogonTrigger><UserId>HOST\\user</UserId></LogonTrigger>",
        "<LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel>",
        "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>",
        "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
        "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
        "<Command>%SystemRoot%\\System32\\conhost.exe</Command><Arguments>--headless \
         \"C:\\Program Files\\A &amp; B\\koshi.exe\" \"serve-router\" \"--runtime-dir\" \
         \"C:\\run\\\\\" ",
    ] {
        assert!(
            task_xml.contains(expected_part),
            "{expected_part}: {task_xml}"
        );
    }
    assert_eq!(
        run_status(&host, &mut system),
        format!(
            "koshi starts when you log in.\nprogram: C:\\Program Files\\A & B\\koshi.exe\n\
             {LOGIN_NOTE}"
        )
    );
}

#[test]
fn each_registration_writes_a_path_with_special_characters_as_text() {
    let root_directory = TempDir::new().expect("a temporary folder");
    let path_text = "/opt/a b/100%/$HOME/\"q\"/x&<y>/é\\z/koshi";
    let render = |init_system| {
        let mut host = build_host(init_system, root_directory.path());
        host.program_path = PathBuf::from(path_text);
        render_command(&host).expect("the path is written")
    };

    assert!(render(InitSystem::Systemd)
        .starts_with("ExecStart=:\"/opt/a b/100%%/$HOME/\\\"q\\\"/x&<y>/é\\\\z/koshi\" "));
    assert!(render(InitSystem::Launchd)
        .contains("<string>/opt/a b/100%/$HOME/\"q\"/x&amp;&lt;y&gt;/é\\z/koshi</string>"));
    assert!(render(InitSystem::Unmanaged)
        .starts_with("'/opt/a b/100%/$HOME/\"q\"/x&<y>/é\\z/koshi' 'serve-router' "));
}

#[test]
fn a_path_that_cannot_be_written_is_refused_before_the_question() {
    let root_directory = TempDir::new().expect("a temporary folder");
    for (init_system, path_text, reason) in [
        (
            InitSystem::Systemd,
            "/opt/a\nb/koshi",
            "holds a control character, such as a newline",
        ),
        (
            InitSystem::Launchd,
            "/opt/a\tb/koshi",
            "holds a control character, such as a newline",
        ),
        (
            InitSystem::TaskScheduler,
            "C:\\%TEMP%\\koshi.exe",
            "holds % or $(, which the Task Scheduler replaces",
        ),
        (
            InitSystem::TaskScheduler,
            "C:\\$(Arg0)\\koshi.exe",
            "holds % or $(, which the Task Scheduler replaces",
        ),
    ] {
        let mut host = build_host(init_system, root_directory.path());
        host.program_path = PathBuf::from(path_text);
        let mut system = StandInSystem::default();

        let (outcome, printed) = run_on(&host, &mut system);

        assert_eq!(
            outcome,
            Err(format!("koshi cannot register {path_text:?}: it {reason}"))
        );
        assert_eq!(printed, Vec::<String>::new());
        assert_eq!(system.ran_commands, Vec::<String>::new());
    }
}

#[cfg(unix)]
#[test]
fn a_path_that_is_not_utf_8_is_refused() {
    use std::os::unix::ffi::OsStrExt as _;

    assert_eq!(
        check_registrable_text(InitSystem::Systemd, std::ffi::OsStr::from_bytes(b"/\xff")),
        Err("koshi cannot register \"/\u{fffd}\": it is not UTF-8".to_string())
    );
}

#[test]
fn a_system_with_no_systemd_registers_nothing_and_names_the_command() {
    let root_directory = TempDir::new().expect("a temporary folder");
    let host = build_host(InitSystem::Unmanaged, root_directory.path());
    let mut system = StandInSystem::default();
    let message = "This machine does not run systemd, so koshi registers nothing. To start koshi \
                   with the machine, have your init system run this command as your account, and \
                   run it again when it fails:\n  '/usr/bin/koshi' 'serve-router' \
                   '--runtime-dir' '/tmp/koshi-1000' '--wait-for-lock' '--autostart'";

    assert_eq!(run_on(&host, &mut system).0, Err(message.to_string()));
    assert_eq!(run_status(&host, &mut system), message);
    assert_eq!(run_off(&host, &mut system).0, Ok(()));
    assert_eq!(system.ran_commands, Vec::<String>::new());
}

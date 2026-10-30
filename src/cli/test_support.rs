//! What the tests of `taw open` and `taw ui open` share: a stand-in `tmux` that answers what
//! they ask of it and records every call, and the readers of what it recorded.

use std::path::{Path, PathBuf};

use super::Ctx;
use crate::config::Config;
use crate::tmux::Tmux;

/// What the stand-in `tmux` answers. Reads come back the way tmux 3.6b prints them, for a
/// 200x50 client (`/dev/ttys001`) at pane `%5` of session `$3`, with no `@agent-wizard-*`
/// options, no agent panes and no saved record; `tmux -V` reports `tmux 3.6b` unless `version` says another; everything
/// that changes something succeeds, except `display-popup`, which exits `popup_exit`, and a
/// `set-option` of the one option `refuses` names.
pub(crate) struct Stub {
    /// The `status` option, as `show-options -g` prints it: `on`, `off` or a row count.
    pub status: &'static str,
    /// How `display-popup` ends, and what it says on stderr when that is not 0.
    pub popup_exit: u8,
    pub popup_says: &'static str,
    /// A client is attached, to session `$0`, and `display-message` finds its size and its
    /// name. With none, `list-clients` prints nothing, the name is empty and the size is a
    /// lone space, as real tmux prints them with no client to ask.
    pub clients: bool,
    /// One session, `main` (`$3`, in /tmp), with one window, is running: what the bar
    /// counts. Without it tmux lists no sessions at all.
    pub running: bool,
    /// A client is attached to the session of pane `%5`, which is what tmux counts in
    /// `#{session_attached}`. Without it that reads 0: the pane is in a session nobody is
    /// looking at, whatever clients there are elsewhere.
    pub watched: bool,
    /// The stand-in keeps session options as a server does: what `set-option -t` sets,
    /// `show-options -v -t` reads back and `set-option -u -t` takes away (the whole of
    /// `status-format` with its rows), and `show-options -t <session> status-format` lists the
    /// rows the session holds. They are files in `options/` beside the log, and `display-popup`
    /// lists them into `options-at-popup`, so a test can say what the session held while the
    /// popup was open. Without it every read finds nothing, whatever was set.
    pub keeps_options: bool,
    /// A `set-option -t` of this option fails, as tmux fails one for a session it can no
    /// longer find, and sets nothing.
    pub refuses: Option<&'static str>,
    /// The client's own process, as `#{client_pid}` reads it (the pane is `%5`): 0 is none.
    pub client_pid: u32,
    /// `has-session` finds no session, as tmux says of one that went.
    pub session_gone: bool,
    /// The tty `list-clients` gives the client, when it is not the default `/dev/ttys001`: a test that
    /// delivers to terminals names a file of its own, since what is listed is opened and written to.
    pub client_tty: Option<PathBuf>,
    /// What `tmux -V` prints.
    pub version: &'static str,
    /// `list-panes` lists one pane, `%5` of session `$3` with a `claude` agent on it, instead of none.
    pub pane: bool,
    /// A `display-message -c <client>` fails `can't find client: <client>` and exits 1, as tmux does of a client
    /// that went (the real one most often prints nothing and succeeds).
    pub gone_client: bool,
    /// `list-panes` fails `no server running on <socket>` and exits 1, as tmux does with no server.
    pub no_server: bool,
}

impl Default for Stub {
    fn default() -> Stub {
        Stub {
            status: "on",
            popup_exit: 0,
            popup_says: "no current client",
            clients: true,
            running: true,
            watched: true,
            keeps_options: false,
            refuses: None,
            client_pid: 0,
            session_gone: false,
            client_tty: None,
            version: "tmux 3.6b",
            pane: false,
            gone_client: false,
            no_server: false,
        }
    }
}

/// The tail of a stand-in `tmux` script: the line is a sequence when it has words that are only `;`, and each
/// command is run in order with the words up to the next `;` as its own, by the script's `one`, which ends the
/// script with its status when a command fails (what the commands before it printed stays printed, nothing after it
/// runs), as real tmux ends a sequence.
const RUN_SEQUENCE: &str = r#"# The line is a sequence when it has words that are only `;`: each command is run in order, with the
# words up to the next `;` as its own.
run_first() {
  _c=$1
  shift
  _m=$#
  _k=0
  while [ $_k -lt $_c ]; do set -- "$@" "$1"; shift; _k=$((_k + 1)); done
  shift $((_m - _c))
  one "$@"
}
while [ $# -gt 0 ]; do
  c=0
  for a in "$@"; do [ "$a" = ';' ] && break; c=$((c + 1)); done
  [ $c -gt 0 ] && run_first "$c" "$@"
  n=$((c + 1))
  [ $n -gt $# ] && n=$#
  shift $n
done"#;

/// The stand-in `tmux` in `dir`, and the log its calls are appended to: one record per call,
/// each argument followed by `\x1f` and the record by `\x1e` and a line break. `Tmux::run` puts `-u` ahead of its arguments, and the
/// stand-in drops it before it looks or logs, so a call reads as its verb and what follows.
pub(crate) fn stub_tmux(dir: &Path, stub: &Stub) -> (Tmux, PathBuf) {
    let log = dir.join("argv.log");
    let script = dir.join("tmux");
    let client = if let Some(tty) = stub.client_tty.as_ref().filter(|_| stub.clients) {
        format!(r"printf '{0}\t{0}\t$0\tmain\n'", tty.display())
    } else if stub.clients {
        r"printf '/dev/ttys001\t/dev/ttys001\t$0\tmain\n'".to_string()
    } else {
        ":".to_string()
    };
    let dims = if stub.clients { "200 50" } else { " " };
    // The client tmux takes as the current one: its name, or nothing with none attached.
    let name = if stub.clients {
        r"echo /dev/ttys001"
    } else {
        ":"
    };
    let attached = u8::from(stub.watched);
    let tty = stub.client_tty.as_ref().map_or_else(
        || "/dev/ttys001".to_string(),
        |tty| tty.display().to_string(),
    );
    let (sessions, windows) = if stub.running {
        (
            r"printf '$3\tmain\t/tmp\t1\t1\t1700000000\t\n'",
            r"printf '@1\t$3\t0\tzsh\t1\t1\tb25f,200x49,0,0,1\n'",
        )
    } else {
        (":", ":")
    };
    // A user option nobody set is an error to `show-options -v`; any other reads empty.
    let unset_read = r#"case "$5" in @*) echo "invalid option: $5" >&2; exit 1 ;; esac"#;
    let store = dir.join("options");
    let (read, rows, keep, drop, at_popup) = if stub.keeps_options {
        std::fs::create_dir_all(&store).unwrap();
        let s = store.display();
        (
            format!(r#"if [ -f '{s}/'"$5" ]; then cat '{s}/'"$5"; echo; else {unset_read}; fi"#),
            format!(
                r#"for f in '{s}'/status-format\[*; do [ -f "$f" ] && printf '%s %s\n' "${{f##*/}}" "$(cat "$f")"; done"#
            ),
            format!(r#"printf '%s' "$5" > '{s}/'"$4""#),
            format!(
                r#"case "$5" in status-format) rm -f '{s}'/status-format\[* ;; *) rm -f '{s}/'"$5" ;; esac"#
            ),
            format!("ls '{s}' > '{}'", dir.join("options-at-popup").display()),
        )
    } else {
        (
            unset_read.to_string(),
            ":".to_string(),
            ":".to_string(),
            ":".to_string(),
            ":".to_string(),
        )
    };
    let refuse = match stub.refuses {
        Some(name) => {
            format!(r#"[ "$4" = '{name}' ] && {{ echo "can't find session: $3" >&2; exit 1; }}"#)
        }
        None => ":".to_string(),
    };
    let panes = dir.join("panes");
    let list_panes = if stub.no_server {
        r#"echo "no server running on /tmp/tmux-501/default" >&2; exit 1"#.to_string()
    } else if stub.pane {
        let row = crate::tmux::listing_line("%5", "", "claude").replacen(
            "\t$0\tone\t",
            "\t$3\tmain\t",
            1,
        );
        std::fs::write(&panes, format!("{row}\n")).unwrap();
        format!("cat '{}'", panes.display())
    } else {
        ":".to_string()
    };
    // A read of the id of the session a `-t` names fails when the session is gone, as tmux fails it.
    let session_id_read = if stub.session_gone {
        r#"for a; do [ "$a" = -t ] && { echo "can't find session: $last" >&2; exit 1; }; done; echo '$3'"#
    } else {
        "echo '$3'"
    };
    let gone_client = if stub.gone_client {
        r#"prev=; for a; do [ "$prev" = -c ] && { echo "can't find client: $a" >&2; exit 1; }; prev=$a; done"#
    } else {
        ":"
    };
    let body = format!(
        r#"#!/bin/sh
[ "$1" = -u ] && shift
{{ for a in "$@"; do printf '%s\037' "$a"; done; printf '\036\n'; }} >> '{log}'
# One command of the line. A command that fails ends the stand-in with its status, as it ends a
# sequence of real tmux: what the commands before it printed stays printed and nothing after it runs.
one() {{
case "$1" in
  -V) echo '{version}' ;;
  list-clients) {client} ;;
  display-message)
    {gone_client}
    for last; do :; done
    case "$last" in
      *client_width*) echo '{dims}' ;;
      *client_name*client_pid*)
        # With no client every client word is empty, whatever the pane is.
        n=$({name})
        if [ -n "$n" ]; then printf '%s\t{client_pid}\t%%5\t{tty}\n' "$n"; else printf '\t\t%%5\t\n'; fi ;;
      *client_pid*) echo '{client_pid} %5' ;;
      '#{{client_name}}') {name} ;;
      '#{{client_session}}'*'#{{client_last_session}}') printf '\tmain\n' ;;
      '#{{client_last_session}}') echo main ;;
      '#{{client_theme}}') echo dark ;;
      '#{{pane_id}}') echo '%5' ;;
      '#{{session_id}}')
        {session_id_read} ;;
      '#{{session_id}} #{{window_id}}') echo '$3 @1' ;;
      '#{{session_attached}}') echo '{attached}' ;;
      *'#{{'*) ;;
      *) for a; do [ "$a" = -p ] && echo "$last"; done ;;
    esac ;;
  show-options)
    case "$2" in
      -g) printf 'status {status}\nstatus-position bottom\n' ;;
      -v) {read} ;;
      -t) {rows} ;;
    esac ;;
  set-option)
    case "$2" in
      -t) {refuse}; {keep} ;;
      -u) [ "$3" = -t ] && {drop} ;;
    esac ;;
  has-session) [ {has_session} -eq 0 ] || {{ echo "can't find session: $3" >&2; exit {has_session}; }} ;;
  list-panes) {list_panes} ;;
  list-sessions) {sessions} ;;
  list-windows) {windows} ;;
  display-popup) {at_popup}; [ {exit} -eq 0 ] || {{ echo '{says}' >&2; exit {exit}; }} ;;
esac
return 0
}}
{sequence}
exit 0
"#,
        log = log.display(),
        status = stub.status,
        version = stub.version,
        exit = stub.popup_exit,
        says = stub.popup_says,
        client_pid = stub.client_pid,
        has_session = u8::from(stub.session_gone),
        sequence = RUN_SEQUENCE,
    );
    std::fs::write(&script, body).unwrap();
    crate::test_exec::make_executable(&script);
    (
        Tmux {
            bin: script,
            socket: None,
        },
        log,
    )
}

/// A `tmux` stand-in that knows some sessions: `display-message -p -t <session>: '#{session_id}'` says the id of a
/// session of `sessions` (target, as `$3` or `=name`, and its id) and fails for any other, as tmux does of a session
/// that is gone; `has-session` is told the same way, and `display-message -p <text>` prints the text. A line that is
/// a sequence of commands is run as real tmux runs one ([`RUN_SEQUENCE`]). Every call is logged as [`stub_tmux`]
/// logs it.
pub(crate) fn sessions_tmux(dir: &Path, sessions: &[(&str, &str)]) -> (Tmux, PathBuf) {
    let log = dir.join("calls");
    let script = dir.join("tmux");
    let cases: String = sessions
        .iter()
        .map(|(target, id)| format!("      '{target}'|'{target}:') echo '{id}'; return 0 ;;\n"))
        .collect();
    let has_cases: String = sessions
        .iter()
        .map(|(target, _)| format!("      '{target}'|'{target}:') return 0 ;;\n"))
        .collect();
    let body = format!(
        r#"#!/bin/sh
[ "$1" = -u ] && shift
{{ for a in "$@"; do printf '%s\037' "$a"; done; printf '\036\n'; }} >> '{log}'
one() {{
case "$1" in
  has-session)
    case "$3" in
{has_cases}    esac
    echo "can't find session: $3" >&2
    exit 1 ;;
  display-message)
    [ "$3" = -t ] || {{ [ "$2" = -p ] && echo "$3"; return 0; }}
    case "$4" in
{cases}    esac
    echo "can't find session: $4" >&2
    exit 1 ;;
esac
return 0
}}
{sequence}
exit 0
"#,
        log = log.display(),
        sequence = RUN_SEQUENCE,
    );
    std::fs::write(&script, body).unwrap();
    crate::test_exec::make_executable(&script);
    (
        Tmux {
            bin: script,
            socket: None,
        },
        log,
    )
}

/// A context over `tmux` with `zoxide add` off: on, it would run the real one, on a path
/// in a temp directory.
///
/// Its folders are in the stand-in's own (`config` and `state` beside its `tmux`), so what a verb
/// reads or writes there, an app's record or the events file, is the test's and no one else's.
pub(crate) fn stub_ctx(tmux: Tmux) -> Ctx {
    let mut cfg = Config::default();
    cfg.sessions.zoxide = false;
    let home = tmux
        .bin
        .parent()
        .map_or_else(std::env::temp_dir, Path::to_path_buf);
    Ctx {
        paths: crate::paths::Paths::rooted_at(home.join("config"), home.join("state")),
        tmux,
        cfg,
        taw_bin: PathBuf::from("/usr/local/bin/taw"),
    }
}

/// Every call the stand-in was run with, in order, as its arguments.
pub(crate) fn calls(log: &Path) -> Vec<Vec<String>> {
    // A call ends with a record separator, since an argument can hold a line break (a format that folds them).
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .split('\u{1e}')
        .map(|record| record.trim_start_matches('\n'))
        .filter(|record| !record.is_empty())
        .map(|record| {
            let record = record.strip_suffix('\u{1f}').unwrap_or(record);
            record.split('\u{1f}').map(str::to_string).collect()
        })
        .collect()
}

/// The calls whose verb is one of `verbs`: what was done to the server, without the reads.
pub(crate) fn changes(log: &Path, verbs: &[&str]) -> Vec<Vec<String>> {
    calls(log)
        .into_iter()
        .filter(|argv| verbs.contains(&argv[0].as_str()))
        .collect()
}

/// Ends the throwaway server `t` names, waits for it to be gone and removes `path`, the file it said
/// it listens on (`#{socket_path}`): tmux leaves that file behind when a server ends, one for every
/// server a run of the tests started. A path that is not a socket file, whose name is not a test
/// server's (`taw-...`) or is not the file of the server `t` names is left alone, and so is the file
/// of a server that is still there ten seconds after it was told to end. The same as
/// `tests/common/shell_env.rs` has for the integration tests, which a unit test cannot include.
pub(crate) fn take_the_socket_away(t: &Tmux, path: &Path) {
    use crate::tmux::Socket;
    use std::os::unix::fs::FileTypeExt;
    use std::time::{Duration, Instant};

    let name_is_a_test_servers = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("taw-") && name != "default");
    let is_a_socket =
        std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket());
    let is_the_file_of_t = match &t.socket {
        Some(Socket::Name(name)) => path.file_name().is_some_and(|file| file == name.as_str()),
        Some(Socket::Path(own)) => own == path,
        None => false,
    };
    if !(name_is_a_test_servers && is_a_socket && is_the_file_of_t) {
        return;
    }
    // `list-sessions` starts nothing: it fails once the server is gone, which is already so for a
    // fixture that ended its server before it came here.
    if t.run(&["list-sessions"]).is_ok() {
        let _ = t.run_ok(&["kill-server"]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while t.run(&["list-sessions"]).is_ok() {
            if Instant::now() > deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    let _ = std::fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_stub(tmux: &Tmux, args: &[&str]) -> std::process::Output {
        std::process::Command::new(&tmux.bin)
            .args(args)
            .output()
            .unwrap()
    }

    /// A `has-session` that finds the session ends no sequence, and one that does not says so on stderr, as tmux does.
    #[test]
    fn has_session_of_the_stand_in_ends_a_sequence_only_when_it_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (tmux, _) = stub_tmux(dir.path(), &Stub::default());
        let out = run_stub(
            &tmux,
            &[
                "has-session",
                "-t",
                "main",
                ";",
                "display-message",
                "-p",
                "after",
            ],
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "after\n");
        assert!(out.status.success());

        let dir = tempfile::tempdir().unwrap();
        let (tmux, _) = stub_tmux(
            dir.path(),
            &Stub {
                session_gone: true,
                ..Stub::default()
            },
        );
        let out = run_stub(
            &tmux,
            &[
                "has-session",
                "-t",
                "main",
                ";",
                "display-message",
                "-p",
                "after",
            ],
        );
        assert!(!out.status.success());
        assert_eq!(out.stdout, b"");
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            "can't find session: main\n"
        );
    }

    /// With no client every `client_*` word of the combined question is empty, as real tmux prints it; with one
    /// the stand-in gives its name, pid, pane and tty.
    #[test]
    fn the_stand_in_answers_the_combined_client_question_empty_with_no_client() {
        let ask = [
            "display-message",
            "-p",
            "#{client_name}\t#{client_pid}\t#{pane_id}\t#{client_tty}",
        ];
        let dir = tempfile::tempdir().unwrap();
        let (tmux, _) = stub_tmux(
            dir.path(),
            &Stub {
                clients: false,
                client_pid: 77,
                ..Stub::default()
            },
        );
        let out = run_stub(&tmux, &ask);
        assert_eq!(String::from_utf8_lossy(&out.stdout), "\t\t%5\t\n");

        let dir = tempfile::tempdir().unwrap();
        let (tmux, _) = stub_tmux(
            dir.path(),
            &Stub {
                client_pid: 77,
                ..Stub::default()
            },
        );
        let out = run_stub(&tmux, &ask);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "/dev/ttys001\t77\t%5\t/dev/ttys001\n"
        );
    }
}

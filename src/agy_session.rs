//! The conversation an Antigravity CLI (`agy`) pane runs, found without its hook.
//!
//! agy's integration hook reports the pane's conversation on `PreInvocation`, which runs before each
//! model call (`src/integration/templates/taw-agent-state-antigravity-cli.sh`). Nothing reports it
//! before the first one: agy has no event at start-up (its `SessionStart` runs when the first prompt
//! creates a conversation, just before that `PreInvocation`, Antigravity CLI 1.5.27). So a pane where
//! agy was started and has not been sent a prompt since held no `@agent_session_id`, and neither did
//! one whose agy started before the integration was installed: `agy -c`, `agy --conversation <id>`
//! and a restored pane sitting at their prompt were saved with nothing to resume, and the next
//! `taw session restore` left them as shells (seen after a reboot, December 2026).
//!
//! The watcher finds the conversation of such a pane itself, from the agy process in front of it:
//!
//! 1. its arguments, when they name one: `--conversation <id>`, `--conversation=<id>`, `-r <id>`,
//!    `--resume <id>` ([`session_from_args`]);
//! 2. otherwise the files it holds open ([`session_from_open_files`]): agy holds a lock on the
//!    conversation it shows (`<data>/presence/<id>.lock`, one per process, Antigravity CLI 1.5.27:
//!    in every live pane read it was the conversation the hook later reported), and keeps the
//!    conversation's folder (`<data>/brain/<id>/` and the folders under it) and its database
//!    (`<data>/conversations/<id>.db`) open. The one lock is the answer; without one, the one
//!    folder, else the one database. Several (an agy that ran subagents holds their folders too) or
//!    none (a fresh agy before its first prompt, which has no conversation yet and holds only the
//!    `presence` folder) is no answer.
//!
//! What is found is written only to a pane that still records agy and still holds no session, in one
//! tmux command (`store::write_found_session`), so a hook's report is never overwritten by it.

use std::path::{Path, PathBuf};

/// The agent kind this module is for.
pub const KIND: &str = "agy";

/// What was found of the conversation an agy process runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub id: String,
    /// The conversation's transcript, when the files said where agy keeps its data and the file is
    /// there: what agy's own hook reports as `transcriptPath`.
    pub path: Option<String>,
    /// Where it came from, for the watcher's log.
    pub from: From,
}

/// Where a [`Found`] conversation came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum From {
    Arguments,
    OpenFiles,
}

/// The conversation agy's arguments (`argv[0]` first) name ([`session_in_args`]).
pub fn session_from_args(argv: &[String]) -> Option<&str> {
    session_in_args(argv.get(1..).unwrap_or_default())
}

/// The conversation the arguments `args` of agy (after its command) name: the value of
/// `--conversation`, `-r` or `--resume` (agy's three spellings of it), as the next argument or after
/// `=`. Reading stops at `--`. `None` for none, and for a value that is no plain session id
/// ([`crate::session::restore::valid_session_id`]): it goes to a pane option and into a resume line.
pub fn session_in_args(args: &[String]) -> Option<&str> {
    let mut args = args.iter();
    let mut found = None;
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        let (flag, value) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (arg.as_str(), None),
        };
        if !matches!(flag, "--conversation" | "-r" | "--resume") {
            continue;
        }
        let Some(value) = value.or_else(|| args.next().map(String::as_str)) else {
            break;
        };
        // The last one given is the one agy takes, as a flag parser does.
        found = Some(value);
    }
    found.filter(|id| !id.starts_with('-') && crate::session::restore::valid_session_id(id))
}

/// Whether `text` is a conversation id as agy writes them: a UUID, 36 characters of hex digits and
/// dashes in the 8-4-4-4-12 shape.
fn is_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// The conversation the open files of an agy process (`paths`, absolute) say it runs, with the folder
/// agy keeps its data in: the one `<data>/presence/<uuid>.lock` among them; with no lock, the one
/// `<data>/brain/<uuid>` folder (or a path under it); with neither, the one
/// `<data>/conversations/<uuid>.db`. `None` when the first kind there is gives several, and when
/// there is none.
pub fn session_from_open_files<S: AsRef<str>>(paths: &[S]) -> Option<(String, PathBuf)> {
    fn one(found: Vec<(String, PathBuf)>) -> Option<(String, PathBuf)> {
        let mut ids: Vec<&str> = found.iter().map(|(id, _)| id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        (ids.len() == 1).then(|| found.into_iter().next()).flatten()
    }
    // `<folder>/<uuid><suffix>`, with the folder named `folder`: the id and the folder above it.
    fn in_folder(path: &Path, folder: &str, suffix: &str) -> Option<(String, PathBuf)> {
        let id = path.file_name()?.to_str()?.strip_suffix(suffix)?;
        let parent = path.parent()?;
        (is_uuid(id) && parent.file_name().is_some_and(|name| name == folder))
            .then(|| Some((id.to_ascii_lowercase(), parent.parent()?.to_path_buf())))
            .flatten()
    }
    let mut locks = Vec::new();
    let mut brains = Vec::new();
    let mut databases = Vec::new();
    for path in paths {
        let path = Path::new(path.as_ref());
        // `<data>/presence/<uuid>.lock`.
        if let Some(found) = in_folder(path, "presence", ".lock") {
            locks.push(found);
            continue;
        }
        let parts: Vec<&std::ffi::OsStr> = path.iter().collect();
        // `<data>/brain/<uuid>[/...]`: the last `brain` followed by a uuid.
        if let Some(at) = parts
            .iter()
            .enumerate()
            .rev()
            .find(|(i, part)| {
                **part == "brain"
                    && parts
                        .get(i + 1)
                        .and_then(|p| p.to_str())
                        .is_some_and(is_uuid)
            })
            .map(|(i, _)| i)
        {
            let data: PathBuf = parts[..at].iter().collect();
            if let Some(id) = parts[at + 1].to_str() {
                brains.push((id.to_ascii_lowercase(), data));
            }
            continue;
        }
        // `<data>/conversations/<uuid>.db`.
        if let Some(found) = in_folder(path, "conversations", ".db") {
            databases.push(found);
        }
    }
    // A lock is agy's own word for the conversation it shows: with one, the folders say nothing more,
    // and with several there is no telling which. So for the folders over the databases.
    if !locks.is_empty() {
        return one(locks);
    }
    if !brains.is_empty() {
        return one(brains);
    }
    one(databases)
}

/// Where agy keeps the transcript of conversation `id`, under its data folder `data`.
pub fn transcript_path(data: &Path, id: &str) -> PathBuf {
    data.join("brain")
        .join(id)
        .join(".system_generated")
        .join("logs")
        .join("transcript_full.jsonl")
}

/// The conversation of the agy process `pid`, whose arguments are `argv` when they could be read: from
/// its arguments, else from its open files ([`open_files`]). The transcript path comes with an id found
/// in its open files when the file is there, and with one from the arguments when agy's default data
/// folder (`~/.gemini/antigravity-cli`) has it.
pub fn find(pid: u32, argv: Option<&[String]>) -> Option<Found> {
    if let Some(id) = argv.and_then(session_from_args) {
        let path = default_data_dir()
            .map(|data| transcript_path(&data, id))
            .filter(|path| path.is_file())
            .and_then(|path| path.to_str().map(str::to_string));
        return Some(Found {
            id: id.to_string(),
            path,
            from: From::Arguments,
        });
    }
    let files = open_files(pid)?;
    let (id, data) = session_from_open_files(&files)?;
    let path = Some(transcript_path(&data, &id))
        .filter(|path| path.is_file())
        .and_then(|path| path.to_str().map(str::to_string));
    Some(Found {
        id,
        path,
        from: From::OpenFiles,
    })
}

/// agy's default data folder, `~/.gemini/antigravity-cli`.
fn default_data_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".gemini").join("antigravity-cli"))
}

/// How long `lsof` has to list a process's open files before it is ended: it runs on the watcher's
/// thread for the pane, and one held up by a mount that does not answer would stop that pane's
/// reads for good. `-b` keeps it from the calls that block on such a mount. One the system cannot
/// end at once (inside such a call all the same) is reaped when it does end, and the pane's reads
/// wait on it until then: `-b` is what keeps that rare.
const LSOF_WITHIN: std::time::Duration = std::time::Duration::from_secs(2);

/// How often a running `lsof` is looked at.
const LSOF_LOOK: std::time::Duration = std::time::Duration::from_millis(20);

/// Where macOS keeps `lsof`: the `PATH` of a tmux job, the watcher's, may hold no `/usr/sbin`.
const SYSTEM_LSOF: &str = "/usr/sbin/lsof";

/// The paths of the files and folders the process `pid` holds open: the targets of `/proc/<pid>/fd`
/// where the system has it (Linux), and `lsof -p <pid>` elsewhere (macOS), its `n` (name) fields,
/// within [`LSOF_WITHIN`]. `None` when neither can be read. Only paths come out; nothing is logged.
pub fn open_files(pid: u32) -> Option<Vec<String>> {
    let fd = PathBuf::from(format!("/proc/{pid}/fd"));
    if let Ok(entries) = std::fs::read_dir(&fd) {
        return Some(
            entries
                .flatten()
                .filter_map(|entry| std::fs::read_link(entry.path()).ok())
                .filter_map(|target| target.to_str().map(str::to_string))
                .collect(),
        );
    }
    let program = if Path::new(SYSTEM_LSOF).is_file() {
        SYSTEM_LSOF
    } else {
        "lsof"
    };
    let mut lsof = std::process::Command::new(program);
    lsof.args(["-n", "-P", "-w", "-b", "-Fn", "-p", &pid.to_string()]);
    // lsof exits 1 when some of what it was asked for was not found, with the rest printed.
    let out = output_within(lsof, LSOF_WITHIN)?;
    Some(names_of_lsof(&String::from_utf8_lossy(&out)))
}

/// What `command` wrote to its standard output, once it has ended by itself within `bound`, however
/// it ended; `None` when it could not be started or the bound passed first, and then it is ended
/// and reaped ([`crate::machine::bounded::run`]).
fn output_within(command: std::process::Command, bound: std::time::Duration) -> Option<Vec<u8>> {
    match crate::machine::bounded::run(&mut (), command, bound, LSOF_LOOK, |_| false, |_| {}) {
        crate::machine::bounded::Ran::Done { stdout, .. } => Some(stdout),
        _ => None,
    }
}

/// The `n` fields `lsof -Fn` printed: one per line, after the `n`.
fn names_of_lsof(out: &str) -> Vec<String> {
    out.lines()
        .filter_map(|line| line.strip_prefix('n'))
        .filter(|name| name.starts_with('/'))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command that does not end in time gives nothing, and is not waited for past its bound; one
    /// that ends gives what it wrote, whatever its exit status.
    #[test]
    fn a_listing_that_does_not_end_in_time_gives_nothing() {
        let began = std::time::Instant::now();
        let mut sleep = std::process::Command::new("sleep");
        sleep.arg("30");
        assert_eq!(
            output_within(sleep, std::time::Duration::from_millis(200)),
            None
        );
        assert!(
            began.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            began.elapsed()
        );
        let mut printed = std::process::Command::new("sh");
        printed.args(["-c", "printf 'n/tmp/a\\n'; exit 1"]);
        assert_eq!(
            output_within(printed, std::time::Duration::from_secs(10)).as_deref(),
            Some(b"n/tmp/a\n".as_slice())
        );
    }

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    const ID: &str = "5b14c069-6c88-472d-aefc-85fac5fc0f60";
    const OTHER: &str = "8543bcb7-3282-4d7c-b005-f385a1d3edd4";

    #[test]
    fn the_arguments_name_the_conversation_in_each_of_agys_spellings() {
        let equals = format!("--conversation={ID}");
        for args in [
            argv(&["agy", "--conversation", ID]),
            argv(&["agy", &equals]),
            argv(&["agy", "--model", "x", "-r", ID]),
            argv(&["agy", "--resume", ID, "--effort", "max"]),
            argv(&["agy", "--conversation", "old", "--conversation", ID]),
        ] {
            assert_eq!(session_from_args(&args), Some(ID), "{args:?}");
        }
    }

    #[test]
    fn arguments_that_name_no_conversation_say_nothing() {
        for args in [
            vec!["agy"],
            vec!["agy", "-c"],
            vec!["agy", "--continue", "--model", "claude-opus-5-5-high"],
            vec!["agy", "--conversation"],
            vec!["agy", "--conversation", "--model"],
            vec!["agy", "--conversation", "a;rm -rf ~"],
            vec!["agy", "--", "--conversation", ID],
            vec!["agy", "-p", "--conversation is a word in this prompt"],
        ] {
            assert_eq!(session_from_args(&argv(&args)), None, "{args:?}");
        }
    }

    #[test]
    fn the_one_open_conversation_folder_is_the_conversation() {
        let data = "/Users/alice/.gemini/antigravity-cli";
        // An `agy -c` at its prompt (Antigravity CLI 1.5.27, `lsof -p`): its conversation's folder and
        // the folders under it.
        let files = vec![
            "/dev/ttys011".to_string(),
            format!("{data}/cli.log"),
            format!("{data}/brain/{OTHER}"),
            format!("{data}/brain/{OTHER}/.system_generated"),
            format!("{data}/brain/{OTHER}/scratch"),
            format!("{data}/conversation_summaries.db"),
        ];
        assert_eq!(
            session_from_open_files(&files),
            Some((OTHER.to_string(), PathBuf::from(data)))
        );
        assert_eq!(
            transcript_path(Path::new(data), OTHER),
            PathBuf::from(format!(
                "{data}/brain/{OTHER}/.system_generated/logs/transcript_full.jsonl"
            ))
        );
    }

    #[test]
    fn an_open_conversation_database_answers_when_no_folder_does() {
        let files = vec![format!(
            "/home/u/.gemini/antigravity-cli/conversations/{ID}.db"
        )];
        assert_eq!(
            session_from_open_files(&files),
            Some((
                ID.to_string(),
                PathBuf::from("/home/u/.gemini/antigravity-cli")
            ))
        );
        // The database's write-ahead files are not the database.
        let wal = vec![format!("/d/conversations/{ID}.db-wal")];
        assert_eq!(session_from_open_files(&wal), None);
    }

    #[test]
    fn the_presence_lock_names_the_conversation_among_many_folders() {
        let data = "/Users/u/.gemini/antigravity-cli";
        const THIRD: &str = "29c601a4-18d1-4c7b-9133-9a603d8c4f24";
        // An agy that ran subagents (Antigravity CLI 1.5.27, `lsof -p`): three conversation folders,
        // the database folder, and one lock, on the conversation its hook reported.
        let mut files = vec![
            format!("{data}/brain"),
            format!("{data}/conversations"),
            format!("{data}/presence"),
            format!("{data}/presence/{ID}.lock"),
        ];
        for id in [THIRD, OTHER, ID] {
            files.push(format!("{data}/brain/{id}"));
            files.push(format!("{data}/brain/{id}/.system_generated"));
            files.push(format!("{data}/brain/{id}/scratch"));
        }
        assert_eq!(
            session_from_open_files(&files),
            Some((ID.to_string(), PathBuf::from(data)))
        );
        // `agy -c` at its prompt: the lock, the folder and the database of the one conversation.
        let continued = vec![
            format!("{data}/conversations/{OTHER}.db"),
            format!("{data}/conversations/{OTHER}.db-wal"),
            format!("{data}/presence/{OTHER}.lock"),
            format!("{data}/brain/{OTHER}"),
        ];
        assert_eq!(
            session_from_open_files(&continued).map(|(id, _)| id),
            Some(OTHER.to_string())
        );
        // Two locks are no answer, whatever the folders say.
        let two = vec![
            format!("{data}/presence/{ID}.lock"),
            format!("{data}/presence/{OTHER}.lock"),
            format!("{data}/brain/{ID}"),
        ];
        assert_eq!(session_from_open_files(&two), None);
        // A lock with no uuid name, or outside a `presence` folder, is no lock.
        let odd = vec![
            format!("{data}/presence/not-a-uuid.lock"),
            format!("{data}/elsewhere/{OTHER}.lock"),
            format!("{data}/brain/{ID}"),
        ];
        assert_eq!(
            session_from_open_files(&odd).map(|(id, _)| id),
            Some(ID.to_string())
        );
    }

    #[test]
    fn arguments_after_the_command_name_the_conversation_too() {
        let args = argv(&["--model", "claude-opus-5-5-high", "--conversation", ID]);
        assert_eq!(session_in_args(&args), Some(ID));
        assert_eq!(session_in_args(&[]), None);
        // `agy --conversation` with argv[0] taken off is the flag alone, with no value.
        assert_eq!(session_from_args(&argv(&["--conversation", ID])), None);
        assert_eq!(session_from_args(&[]), None);
    }

    #[test]
    fn several_conversations_or_none_are_no_answer() {
        let several = vec![
            format!("/d/brain/{ID}"),
            format!("/d/brain/{OTHER}/scratch"),
            format!("/d/conversations/{ID}.db"),
        ];
        assert_eq!(session_from_open_files(&several), None);
        // A fresh agy before its first prompt holds no conversation: the `presence` folder alone.
        let fresh = vec![
            "/d/presence".to_string(),
            "/d/cli.log".to_string(),
            "/d/conversation_summaries.db".to_string(),
            "/d/brain".to_string(),
            "/d/brain/not-a-uuid".to_string(),
        ];
        assert_eq!(session_from_open_files(&fresh), None);
        // Folders win over databases: an orchestrator holds many databases and one folder.
        let orchestrator = vec![
            format!("/d/brain/{ID}"),
            format!("/d/conversations/{ID}.db"),
            format!("/d/conversations/{OTHER}.db"),
        ];
        assert_eq!(
            session_from_open_files(&orchestrator).map(|(id, _)| id),
            Some(ID.to_string())
        );
    }

    #[test]
    fn lsof_names_are_its_n_fields() {
        let out = format!("p123\nfcwd\nn/Users/a\nf3\nn/d/brain/{ID}\nf4\nnlocalhost:443\n");
        assert_eq!(
            names_of_lsof(&out),
            vec!["/Users/a".to_string(), format!("/d/brain/{ID}")]
        );
    }
}

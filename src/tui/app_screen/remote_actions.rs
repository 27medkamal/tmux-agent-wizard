//! The verbs the app runs on a machine's rows (close a pane, rename a window, remove a worktree), each on a
//! thread of its own so that a key and a frame never wait for a machine.
//!
//! One verb is in flight per machine at most: a second one for the machine is refused by [`RemoteActions::start`]
//! and nothing is sent. The verb is the far `taw` over the same ssh as the machines' other short verbs
//! ([`ssh::command`] with `Mode::Command`), run by [`bounded::run`] for at most its bound ([`crate::machine::actions::bound`]:
//! twenty seconds, and twenty for each session of a group closed together). It is never tried a second time:
//! a verb that timed out may have run over there, and the person looks again before trying once more.
//!
//! The answer comes back as a [`Reply`] ([`classify`]) through [`RemoteActions::poll`], which the app calls
//! every tick, with the `token` the caller gave the verb so that it can tell which action answered (an
//! answer for a row that moved away is the caller's to drop). The hint that says `waiting for studio` after two
//! seconds is read off the clock the app gives ([`App::wall_ms`] has a fixed one under test); the end of a verb
//! whose thread has not answered a few seconds after its bound is read off the monotonic clock, from the start
//! of the verb, so that a wall clock that jumps (or a Mac that slept) gives no verb up early.
//!
//! Dropping [`RemoteActions`] kills and reaps every ssh in flight itself (the child is shared with the thread
//! that runs it, [`Ender`]) and then waits a bounded moment for the threads, as [`super::remote_preview`] does,
//! so no ssh outlives the app, whether or not its thread is scheduled in time.

use std::collections::HashMap;
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use super::Feed;
use super::machine::Route;
use crate::machine::actions::{Reply, bound, classify, remote_argv};
use crate::machine::bounded::{self, Ender, Ran};
use crate::machine::ssh::{self, Mode, Ssh};
use crate::machine::{Machine, split_id, words};
use crate::paths::Paths;
use crate::tui::Lending;
use crate::tui::actions::Action;
use crate::tui::app::App;
use crate::tui::picker::FarAnswer;

/// How long a verb has been running when the hint line starts to say `waiting for <machine>`.
pub(super) const HINT_AFTER: Duration = Duration::from_secs(2);

/// How long after its bound a verb whose thread has still not answered is given up on (the thread has to
/// end its ssh and reap it, which takes a few looks): the reply is a timeout, the thread is told to end,
/// and the machine's slot stays taken until it has.
const GIVE_UP_AFTER: Duration = Duration::from_secs(5);

/// How long after a session was made on a machine the list may take to show its row, for the app to go in.
pub(super) const SESSION_WAIT: Duration = Duration::from_secs(5);

/// How often a verb in flight is looked at by the thread that runs it.
const LOOK: Duration = Duration::from_millis(30);

/// How long dropping waits for the verbs it ended to say they are over (their ssh killed and reaped).
const DROP_WAIT: Duration = Duration::from_millis(300);

/// The ssh command that runs `action` on `machine`: [`remote_argv`] over [`ssh::command`]. `None` when the
/// action has no verb over there, or its target is not an id the verb takes (the caller says so in a toast).
pub(super) fn command(
    ssh: &Ssh,
    paths: &Paths,
    machine: &Machine,
    action: &Action,
) -> Option<Command> {
    let argv = remote_argv(action);
    if argv.is_empty() {
        return None;
    }
    Some(command_of(ssh, paths, machine, &argv))
}

/// The ssh command that runs the far taw with `argv` on `machine` (a test's seam in its place).
fn command_of(ssh: &Ssh, paths: &Paths, machine: &Machine, argv: &[String]) -> Command {
    #[cfg(test)]
    if let Some(command) = seam::command(argv) {
        return command;
    }
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    ssh::command(ssh, paths, machine, Mode::Command, &words)
}

/// How long a machine's picker waits for its folders: a verb's bound.
const FOLDERS_BOUND: Duration = Duration::from_secs(20);

/// How much of a verb's standard error is kept for [`classify`] when it asks for it (about 2 KiB).
const STDERR_TAIL: usize = 2048;

/// What a verb that has ended came to, and which one it was.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Finished {
    pub machine: String,
    /// The `token` [`RemoteActions::start`] was given.
    pub token: u64,
    pub reply: Reply,
    /// What the verb printed when it ran to its end (a worktree's record, for a created one), else empty.
    pub stdout: Vec<u8>,
}

/// A verb that has not answered yet.
struct Flight {
    token: u64,
    /// What the thread says when the run is over.
    ran: Receiver<Ran>,
    /// Ends the run: its ssh is killed and reaped, by the thread at its next look or at once by [`Ender::end`].
    ender: Arc<Ender>,
    /// The app's clock when the verb was started, in milliseconds (the hint's).
    began_ms: u64,
    /// When the verb was started on the monotonic clock (the give-up's).
    began: Instant,
    bound: Duration,
    /// The reply was given already (a thread that did not answer in time): the slot is held until the
    /// thread has ended its ssh, and nothing is said twice.
    given_up: bool,
    /// The hint line said `waiting for <machine>` for this verb already: it says it once.
    hinted: bool,
}

/// Why a verb was not started.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    /// A verb is in flight for the machine already.
    Busy,
    /// The thread that runs the verb could not be made (the system's limit): nothing ran.
    NotRun(String),
}

/// The verbs in flight, one per machine, by the machine's name.
#[derive(Default)]
pub(super) struct RemoteActions {
    flights: HashMap<String, Flight>,
}

impl RemoteActions {
    /// Whether a verb is in flight for `machine`.
    pub(super) fn busy(&self, machine: &str) -> bool {
        self.flights.contains_key(machine)
    }

    /// Whether the verb in flight for `machine` was given up on: its reply was given (`TimedOut`) and the slot is
    /// held only until its thread has ended its ssh.
    pub(super) fn given_up(&self, machine: &str) -> bool {
        self.flights
            .get(machine)
            .is_some_and(|flight| flight.given_up)
    }

    /// Whether nothing is in flight.
    #[cfg(test)]
    pub(super) fn is_idle(&self) -> bool {
        self.flights.is_empty()
    }

    /// Starts `command` (the ssh of a verb on `machine`: [`command`]) on a thread of its own, to be ended after
    /// `bound` ([`crate::machine::actions::bound`]), at the app's `now_ms`. Refused when a verb is in flight for the
    /// machine already, or the thread cannot be made: then `command` is not run and nothing is sent.
    pub(super) fn begin(
        &mut self,
        machine: &str,
        token: u64,
        command: Command,
        bound: Duration,
        now_ms: u64,
    ) -> Result<(), Refusal> {
        self.begin_with_look(machine, token, command, bound, now_ms, LOOK, 0)
    }

    /// [`Self::begin`] that also keeps the last [`STDERR_TAIL`] bytes of the verb's standard error, which
    /// [`classify`] reads when the verb ends with status 2 and no envelope.
    pub(super) fn begin_keeping_stderr(
        &mut self,
        machine: &str,
        token: u64,
        command: Command,
        bound: Duration,
        now_ms: u64,
    ) -> Result<(), Refusal> {
        self.begin_with_look(machine, token, command, bound, now_ms, LOOK, STDERR_TAIL)
    }

    /// [`Self::begin`] with the thread's look set (a test gives it a long one, so that only what the app does itself
    /// can end the child in time).
    #[allow(clippy::too_many_arguments)]
    fn begin_with_look(
        &mut self,
        machine: &str,
        token: u64,
        command: Command,
        bound: Duration,
        now_ms: u64,
        look: Duration,
        keep_stderr: usize,
    ) -> Result<(), Refusal> {
        if self.busy(machine) {
            return Err(Refusal::Busy);
        }
        let ender = Ender::new();
        let ran =
            launch(command, bound, ender.clone(), look, keep_stderr).map_err(Refusal::NotRun)?;
        self.flights.insert(
            machine.to_string(),
            Flight {
                token,
                ran,
                ender,
                began_ms: now_ms,
                began: Instant::now(),
                bound,
                given_up: false,
                hinted: false,
            },
        );
        Ok(())
    }

    /// [`Self::begin`] as a yes or no.
    #[cfg(test)]
    pub(super) fn start(
        &mut self,
        machine: &str,
        token: u64,
        command: Command,
        bound: Duration,
        now_ms: u64,
    ) -> bool {
        self.begin(machine, token, command, bound, now_ms).is_ok()
    }

    /// The verbs that have ended by `now` (the monotonic clock). A verb whose thread has not answered by its bound
    /// and [`GIVE_UP_AFTER`] from its start is told to end and answers `TimedOut`; it keeps its machine's slot
    /// until its thread is over. A thread that died without answering is `NoAnswer`. In the order of the
    /// machines' names.
    pub(super) fn poll(&mut self, now: Instant) -> Vec<Finished> {
        let mut finished = Vec::new();
        self.flights
            .retain(|machine, flight| match flight.ran.try_recv() {
                Ok(ran) => {
                    if !flight.given_up {
                        let stdout = match &ran {
                            Ran::Done { stdout, .. } => stdout.clone(),
                            _ => Vec::new(),
                        };
                        finished.push(Finished {
                            machine: machine.clone(),
                            token: flight.token,
                            reply: classify(machine, ran, flight.bound),
                            stdout,
                        });
                    }
                    false
                }
                Err(TryRecvError::Disconnected) => {
                    if !flight.given_up {
                        finished.push(Finished {
                            machine: machine.clone(),
                            token: flight.token,
                            reply: Reply::NoAnswer,
                            stdout: Vec::new(),
                        });
                    }
                    false
                }
                Err(TryRecvError::Empty) => {
                    if !flight.given_up
                        && now.saturating_duration_since(flight.began) >= give_up(flight)
                    {
                        flight.ender.set();
                        flight.given_up = true;
                        finished.push(Finished {
                            machine: machine.clone(),
                            token: flight.token,
                            reply: Reply::TimedOut {
                                secs: flight.bound.as_secs(),
                            },
                            stdout: Vec::new(),
                        });
                    }
                    true
                }
            });
        finished.sort_by(|a, b| a.machine.cmp(&b.machine));
        finished
    }

    /// The machine whose hint is due at `now_ms`: the verb that has waited longest of those that have waited
    /// [`HINT_AFTER`], have not been given up on and have not been hinted yet.
    fn due(&self, now_ms: u64) -> Option<&str> {
        self.flights
            .iter()
            .filter(|(_, flight)| {
                !flight.given_up && !flight.hinted && hint_due(flight.began_ms, now_ms)
            })
            .min_by(|(a, x), (b, y)| x.began_ms.cmp(&y.began_ms).then_with(|| a.cmp(b)))
            .map(|(machine, _)| machine.as_str())
    }

    /// What the hint line says at `now_ms`: `waiting for <machine>` for the verb that has waited longest
    /// when it has waited [`HINT_AFTER`], nothing before (and nothing once it was said, [`Self::hinted`]).
    #[cfg(test)]
    pub(super) fn hint(&self, now_ms: u64) -> Option<String> {
        self.due(now_ms).map(words::waiting)
    }

    /// Takes the hint that is due at `now_ms` and marks it said: a verb is hinted once.
    pub(super) fn take_hint(&mut self, now_ms: u64) -> Option<String> {
        let machine = self.due(now_ms)?.to_string();
        self.flights.get_mut(&machine)?.hinted = true;
        Some(words::waiting(&machine))
    }
}

/// Whether a verb started at `began_ms` has waited long enough, at `now_ms`, for the hint line to say so.
pub(super) fn hint_due(began_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(began_ms) >= HINT_AFTER.as_millis() as u64
}

/// How long after its start a verb's thread is given up on.
fn give_up(flight: &Flight) -> Duration {
    flight.bound + GIVE_UP_AFTER
}

impl Drop for RemoteActions {
    /// Kills and reaps every ssh in flight itself, then waits a bounded moment for the threads that ran them
    /// (they see their child gone and end), so no ssh outlives the app.
    fn drop(&mut self) {
        for flight in self.flights.values() {
            flight.ender.end();
        }
        let deadline = Instant::now() + DROP_WAIT;
        for flight in self.flights.values() {
            let left = deadline.saturating_duration_since(Instant::now());
            let _ = flight.ran.recv_timeout(left);
        }
    }
}

/// Runs `command` by [`bounded::run_in`] on a thread of its own that sends how it ended, within `bound` or as
/// soon as `ender` ends it: then the process is killed and reaped. The error is why the thread could not be
/// made (nothing ran).
fn launch(
    command: Command,
    bound: Duration,
    ender: Arc<Ender>,
    look: Duration,
    keep_stderr: usize,
) -> Result<Receiver<Ran>, String> {
    let (sent, ran) = mpsc::channel();
    std::thread::Builder::new()
        .spawn(move || {
            let ran = bounded::run_keeping_stderr(
                &ender,
                &mut (),
                command,
                bound,
                look,
                keep_stderr,
                |_| false,
                |_| {},
            );
            let _ = sent.send(ran);
        })
        .map_err(|err| err.to_string())?;
    Ok(ran)
}

/// `action` with the machine's name taken off its ids (`studio:%16` is `%16` over there), and the machine, when
/// the action has a verb and its target is a machine's. `None` for this Mac's own actions and the ones that go
/// somewhere rather than do something. An id of another machine than the first is left as it is, so that
/// [`remote_argv`] refuses it.
pub(super) fn unprefixed(action: &Action) -> Option<(String, Action)> {
    let first = match action {
        Action::KillPane { pane }
        | Action::RenameAgent { pane, .. }
        | Action::MarkUnread { pane }
        | Action::MarkRead { pane } => pane,
        Action::KillWorkspace { session }
        | Action::KillGroup { session }
        | Action::RenameWorkspace { session, .. } => session,
        Action::RenameWindow { window, .. } => window,
        Action::NewWorktree { workspace, .. } | Action::RemoveWorktree { workspace, .. } => {
            workspace
        }
        _ => return None,
    };
    let machine = split_id(first).0?.to_string();
    let raw = |id: &str| match split_id(id) {
        (Some(name), raw) if name == machine => raw.to_string(),
        _ => id.to_string(),
    };
    let stripped = match action {
        Action::KillPane { pane } => Action::KillPane { pane: raw(pane) },
        Action::MarkUnread { pane } => Action::MarkUnread { pane: raw(pane) },
        Action::MarkRead { pane } => Action::MarkRead { pane: raw(pane) },
        Action::KillWorkspace { session } => Action::KillWorkspace {
            session: raw(session),
        },
        Action::KillGroup { session } => Action::KillGroup {
            session: raw(session),
        },
        Action::RenameAgent { pane, name } => Action::RenameAgent {
            pane: raw(pane),
            name: name.clone(),
        },
        Action::RenameWorkspace { session, name } => Action::RenameWorkspace {
            session: raw(session),
            name: name.clone(),
        },
        Action::RenameWindow { window, name } => Action::RenameWindow {
            window: raw(window),
            name: name.clone(),
        },
        Action::NewWorktree { workspace, branch } => Action::NewWorktree {
            workspace: raw(workspace),
            branch: branch.clone(),
        },
        Action::RemoveWorktree { workspace, force } => Action::RemoveWorktree {
            workspace: raw(workspace),
            force: *force,
        },
        _ => return None,
    };
    Some((machine, stripped))
}

/// What the app remembers of a verb it sent to a machine, until the machine answers.
struct Pending {
    token: u64,
    /// The action as the app made it, with the machine's name on its ids: what a question asked of the answer runs.
    action: Action,
    /// [`App::cursor_id`] when the key was pressed: the answer asks its question only of that row.
    row: Option<String>,
    /// For a group close: the session's name in the list, and how many sessions the group has (its own
    /// included), as they were when the key was pressed: the toast of the close says them.
    group: Option<(String, usize)>,
    /// The sessions of the machine (by name) the app went into while the verb was in flight: an answer that
    /// names one of them is about getting there, and the person has been in it since, so it says nothing.
    entered: Vec<String>,
}

/// The verbs sent to machines and what each was for, over the worker that runs them.
#[derive(Default)]
pub(super) struct Rows {
    worker: RemoteActions,
    /// The asks of the machines' pickers for their folders, one per machine, apart from the verbs so that a
    /// list on its way never makes Enter wait or refuse.
    lists: RemoteActions,
    pending: HashMap<String, Pending>,
    next_token: u64,
    /// A session just made on a machine, whose row the list has not shown yet: the app goes in when it does.
    pub(super) awaiting: Option<Awaiting>,
    /// The last session a machine said it made for `n`, and the toast that said so (machine, name, toast): the
    /// toast comes down when the app goes into that session, however it went in.
    made: Option<(String, String, String)>,
}

/// The session a machine made for the app's `n`, waited for in the list ([`SESSION_WAIT`]).
pub(super) struct Awaiting {
    machine: String,
    name: String,
    /// The row the cursor was on when `n` was pressed ([`App::row_identity`]): the wait ends when it leaves it.
    at: Option<String>,
    pub(super) since: Instant,
    /// The toast that said the session was made: it is taken down when the app goes in, so that it is not
    /// there when the app comes back.
    said: String,
}

impl Rows {
    /// Whether a verb is in flight for `machine`.
    pub(super) fn busy(&self, machine: &str) -> bool {
        self.worker.busy(machine)
    }

    /// The app went into the session called `session` on `machine` (`None` when the list does not have it yet),
    /// whichever way it went in: nothing about getting there is left for when it is back. The wait to go into a
    /// session `n` made is dropped whatever session this was ([`Rows::went_in_somewhere`]): the person went where
    /// they chose, so nothing from before goes in anywhere after the return. The answer of a verb in flight there
    /// that names it (an `n` whose session was gone into by its row before the answer came) says nothing; and the
    /// toast that said it was made (the wait's, when it waited for this very session), or that a worktree is
    /// opening on `machine` (when no `w` is still in flight there), comes down.
    pub(super) fn went_into(&mut self, app: &mut App, machine: &str, session: Option<&str>) {
        let mut trip = Vec::new();
        let waited = self.went_in_somewhere();
        if let Some(session) = session {
            if let Some(sent) = self.pending.get_mut(machine) {
                sent.entered.push(session.to_string());
            }
            if let Some(waiting) =
                waited.filter(|waiting| waiting.machine == machine && waiting.name == session)
            {
                trip.push(waiting.said);
            }
            if self
                .made
                .as_ref()
                .is_some_and(|(at, name, _)| at == machine && name == session)
            {
                trip.extend(self.made.take().map(|(.., said)| said));
            }
        }
        let opening = self
            .pending
            .get(machine)
            .is_some_and(|sent| matches!(sent.action, Action::NewWorktree { .. }));
        if !opening {
            trip.push(words::opening_worktree(machine));
        }
        if app
            .toast
            .as_ref()
            .is_some_and(|(words, _)| trip.contains(words))
        {
            app.toast = None;
        }
    }

    /// The app went into a session, on this machine or another, by any path: the wait to go into a session `n`
    /// made is over, so that nothing goes in to it on its own once the app is back. Returns the wait, for the
    /// caller that takes its toast down; its toast is left as it is here.
    pub(super) fn went_in_somewhere(&mut self) -> Option<Awaiting> {
        self.awaiting.take()
    }

    /// Sends `action` (as the app made it) on `command` to `machine`, which is the one the row belongs to,
    /// named by the key's own ids. Says in a toast why nothing was sent: the action has no id to send, or the
    /// verb could not be started. A machine still answering the last action is [`Feed::perform_remote`]'s to
    /// say, before this: `send` refuses it silently, so a new caller must check [`Rows::busy`] and toast
    /// first, as `perform_remote` does. A new worktree says it is opening while it waits.
    pub(super) fn send(
        &mut self,
        app: &mut App,
        machine: &str,
        command: Option<Command>,
        action: &Action,
        bound: Duration,
    ) {
        let Some(command) = command else {
            app.toast(words::no_id_to_send(machine));
            return;
        };
        self.next_token += 1;
        let token = self.next_token;
        // A new session's `open` and a mark's `unseen` keep their stderr: only clap's own words tell an old taw
        // from a wrapper.
        let begun = if matches!(
            action,
            Action::NewRemoteSession { .. } | Action::MarkUnread { .. }
        ) {
            self.worker
                .begin_keeping_stderr(machine, token, command, bound, app.wall_ms())
        } else {
            self.worker
                .begin(machine, token, command, bound, app.wall_ms())
        };
        match begun {
            Ok(()) => {}
            // The caller said so already ([`Feed::perform_remote`] checks first); nothing is sent.
            Err(Refusal::Busy) => {
                debug_assert!(false, "send was called for a busy machine: toast first");
                return;
            }
            Err(Refusal::NotRun(why)) => {
                app.toast(words::ssh_not_run(machine, &why));
                return;
            }
        }
        if matches!(action, Action::NewWorktree { .. }) {
            app.toast(words::opening_worktree(machine));
        }
        let group = match action {
            Action::KillGroup { session } => {
                Some((app.session_name_of(session), app.group_size(session)))
            }
            _ => None,
        };
        self.pending.insert(
            machine.to_string(),
            Pending {
                token,
                action: action.clone(),
                row: app.row_identity(),
                group,
                entered: Vec::new(),
            },
        );
    }

    /// What the machines answered by the app's clock: each answer is said, or asked about, or (a created
    /// worktree) a route to go in by, which the screen follows. An answer that comes when the token is not the
    /// one sent, or the cursor has left the row it was for, or something else is open, says only its toast.
    pub(super) fn settle(&mut self, app: &mut App) -> Vec<Route> {
        self.settle_lists(app, Instant::now());
        let now = app.wall_ms();
        let finished = self.worker.poll(Instant::now());
        let mut routes = Vec::new();
        let answered = !finished.is_empty();
        for done in finished {
            let machine = done.machine.as_str();
            let sent = self.pending.remove(machine);
            let current = sent.as_ref().filter(|sent| sent.token == done.token);
            let session_term = sent.as_ref().and_then(|sent| match &sent.action {
                Action::NewRemoteSession { term, .. } => Some(term.as_str()),
                _ => None,
            });
            let here = current
                .is_some_and(|sent| sent.row == app.row_identity() && !app.overlay.is_open());
            match (done.reply, current) {
                // A session made over there: said, and when the cursor is still where `n` was pressed, gone
                // in to once the list shows its row.
                (Reply::Done, Some(sent))
                    if matches!(sent.action, Action::NewRemoteSession { .. }) =>
                {
                    match crate::machine::actions::session_opened(&done.stdout) {
                        // The app went into that session while the answer was on its way: nothing about
                        // getting there is said when it is back, and it is not gone into again.
                        Some((name, ..)) if sent.entered.contains(&name) => {}
                        Some((name, created, dir)) => {
                            let said = words::session_made(machine, &name, &dir, created);
                            app.toast(said.clone());
                            self.made = Some((machine.to_string(), name.clone(), said.clone()));
                            if !app.overlay.is_open()
                                && cursor_is_where_n_was_pressed(app, &sent.row, machine, &name)
                            {
                                self.awaiting = Some(Awaiting {
                                    machine: machine.to_string(),
                                    name,
                                    at: sent.row.clone(),
                                    since: Instant::now(),
                                    said,
                                });
                            }
                        }
                        None => app.toast(words::session_made_unreadable(machine)),
                    }
                }
                // Only the far taw's own clap refusing `--no-switch` says to update it.
                (Reply::OldTaw, _) => app.toast(words::update_taw_to_make_sessions(machine)),
                (Reply::OldTawUnread, _) => app.toast(words::update_taw_to_mark_unread(machine)),
                // `open` says `not_found` for a folder or a term that is nowhere: the far words, or the folder's
                // own when it said none, and never "row gone", whether or not the token is the one sent.
                (Reply::Gone, _) if session_term.is_some() => {
                    let said = crate::machine::actions::error_message(&done.stdout)
                        .filter(|said| !said.trim().is_empty());
                    app.toast(match said {
                        Some(said) => words::refused(machine, &said),
                        None => words::no_folder(
                            machine,
                            &crate::machine::clean::plain(session_term.unwrap_or_default()),
                        ),
                    });
                }
                (Reply::Usage(said), _) => {
                    app.toast(crate::machine::actions::usage_words(machine, &said))
                }
                (Reply::Done, Some(sent)) if here => {
                    if matches!(sent.action, Action::NewWorktree { .. }) {
                        match created(&done.stdout) {
                            Some(workspace) => routes.push(Route::OpenFirst {
                                machine: machine.to_string(),
                                workspace,
                            }),
                            None => app.toast(words::worktree_open_unreadable(machine)),
                        }
                    } else if let Some(said) = done_words(machine, sent, &done.stdout) {
                        app.toast(said);
                    }
                }
                // The verb ran, and the row, or the screen, is not where the key was pressed: the toast is
                // all that is left to say, and nothing is gone in to.
                (Reply::Done, Some(sent)) => {
                    if matches!(sent.action, Action::NewWorktree { .. }) {
                        app.toast(words::worktree_made_not_opened(machine));
                    } else if let Some(said) = done_words(machine, sent, &done.stdout) {
                        app.toast(said);
                    }
                }
                (Reply::Done, None) => {}
                (Reply::HookRefused { label, why }, _) => {
                    app.toast(words::hook_refused(machine, &label, &why));
                }
                (Reply::GroupCloseRequired, Some(sent)) if here => {
                    if !app.ask_group_close(machine, &sent.action) {
                        app.toast(words::answered_late(machine));
                    }
                }
                (Reply::Dirty, Some(sent)) if here => {
                    if !app.ask_dirty(&sent.action) {
                        app.toast(words::answered_late(machine));
                    }
                }
                (Reply::GroupCloseRequired | Reply::Dirty, _) => {
                    app.toast(words::answered_late(machine));
                }
                (Reply::Gone, _) => app.toast(words::row_gone(machine)),
                (Reply::Refused(said), _) => app.toast(said),
                (Reply::NoAnswer, _) => app.toast(words::no_answer(machine)),
                (Reply::TimedOut { secs }, _) => app.toast(words::timed_out(machine, secs)),
            }
        }
        routes.extend(self.go_in_to_awaited(app));
        // The hint is said once per verb, and never over another toast: it waits for an empty slot.
        if !answered
            && app.live_toast().is_none()
            && let Some(hint) = self.worker.take_hint(now)
        {
            app.toast(hint);
        }
        routes
    }
}

impl Rows {
    /// Whether a machine's picker is still waiting for its folders.
    #[cfg(test)]
    pub(super) fn listing(&self, machine: &str) -> bool {
        self.lists.busy(machine)
    }

    /// What the machines answered their pickers' asks for folders, handed to the app ([`App::far_answered`]).
    fn settle_lists(&mut self, app: &mut App, now: Instant) {
        for done in self.lists.poll(now) {
            let machine = done.machine.as_str();
            let answer = match done.reply {
                Reply::Done => match crate::machine::actions::candidates_offered(&done.stdout) {
                    Some(folders) => FarAnswer::Folders(folders),
                    None => FarAnswer::Said(words::folders_unreadable(machine)),
                },
                Reply::OldTaw => FarAnswer::OldTaw,
                Reply::OldTawUnread => FarAnswer::Said(words::update_taw_to_mark_unread(machine)),
                Reply::Usage(said) => {
                    FarAnswer::Said(crate::machine::actions::usage_words(machine, &said))
                }
                Reply::Refused(said) => FarAnswer::Said(said),
                Reply::HookRefused { label, why } => {
                    FarAnswer::Said(words::hook_refused(machine, &label, &why))
                }
                Reply::Gone | Reply::GroupCloseRequired | Reply::Dirty => {
                    FarAnswer::Said(words::refused(
                        machine,
                        &crate::machine::actions::error_message(&done.stdout).unwrap_or_default(),
                    ))
                }
                Reply::NoAnswer => FarAnswer::Said(words::no_answer(machine)),
                Reply::TimedOut { secs } => FarAnswer::Said(words::timed_out(machine, secs)),
            };
            app.far_answered(machine, answer);
        }
    }

    /// The route into the session a machine made for `n`, when the list shows its row: the row is selected and
    /// the route is the one Enter on it takes. The wait ends with no route, before the list is looked at, when
    /// the cursor has left the row `n` was pressed on, something is open over the list, or [`SESSION_WAIT`]
    /// has passed: nothing is selected and the toast stays. A row the filter hides ends it too, with `sel`
    /// as it was.
    fn go_in_to_awaited(&mut self, app: &mut App) -> Option<Route> {
        let waiting = self.awaiting.as_ref()?;
        let said = waiting.said.clone();
        let is_awaited = |space: &crate::tui::data::SpaceRow| {
            is_session_of(app, space, &waiting.machine, &waiting.name)
        };
        if !cursor_is_where_n_was_pressed(app, &waiting.at, &waiting.machine, &waiting.name)
            || app.overlay.is_open()
            || waiting.since.elapsed() >= SESSION_WAIT
        {
            self.awaiting = None;
            return None;
        }
        let space = app.snap.spaces.iter().position(is_awaited)?;
        let shown = app
            .rows
            .rows
            .iter()
            .position(|row| matches!(row, crate::tui::tree::Row::Session(s) if *s == space));
        self.awaiting = None;
        let at = shown?;
        let session = app.snap.spaces[space].session_id.clone();
        app.sel = at;
        let active_pane_of = |id: &str| {
            app.snap
                .spaces
                .iter()
                .find(|space| space.session_id == id)
                .and_then(|space| space.active_pane_id.clone())
        };
        let route = super::machine::route(&Action::SwitchWorkspace { session }, active_pane_of);
        // Going in: the toast that said the session was made is about getting there, and is not on the list when
        // the app comes back (a toast put up since is another's, and stays).
        if route.is_some() && app.toast.as_ref().is_some_and(|(words, _)| *words == said) {
            app.toast = None;
        }
        route
    }
}

/// Whether `space` is the session called `name` on `machine`.
fn is_session_of(app: &App, space: &crate::tui::data::SpaceRow, machine: &str, name: &str) -> bool {
    space.session_name == name
        && space
            .machine
            .and_then(|at| app.snap.machines.get(at))
            .is_some_and(|header| header.name == machine)
}

/// Whether the cursor is where `n` was pressed (`at`, the row's identity then) for the session `name` that
/// `machine` made: on the same row, or, when `n` was pressed on the machine's empty-machine row, on that
/// machine's row of the new session, which replaces the empty row at the same place. The answer to `open` and
/// the wait for the row both ask this, so that the list showing the session before or after the answer comes
/// makes no difference.
fn cursor_is_where_n_was_pressed(
    app: &App,
    at: &Option<String>,
    machine: &str,
    name: &str,
) -> bool {
    if at == &app.row_identity() {
        return true;
    }
    let empty_row = format!("empty row of {machine}");
    at.as_deref() == Some(empty_row.as_str())
        && matches!(app.current(), Some(crate::tui::tree::Row::Session(s))
            if is_session_of(app, &app.snap.spaces[*s], machine, name))
}

/// What the popup says when its own action has run, said of `machine`'s: a group closed (the session and how
/// many worktree sessions went with it), an agent renamed, a worktree removed. The popup says nothing of a pane
/// or a session closed or a name changed, and neither does this.
fn done_words(machine: &str, sent: &Pending, stdout: &[u8]) -> Option<String> {
    match &sent.action {
        Action::KillGroup { .. } => {
            let (name, sessions) = sent.group.as_ref()?;
            // The count is the far side's own, as its reply names the worktree sessions it closed; the list's
            // count at the key is only for a reply that does not.
            let closed = crate::machine::actions::worktree_sessions_closed(stdout)
                .unwrap_or_else(|| sessions.saturating_sub(1));
            Some(crate::tui::actions::group_closed_toast(
                &words::on_machine(machine, name),
                closed,
            ))
        }
        Action::RenameAgent { name, .. } => Some(crate::tui::actions::agent_renamed_toast(name)),
        // Marked: the row's next state says it. Not marked: the far verb's reason.
        Action::MarkUnread { .. } => crate::machine::actions::unseen_refusal(stdout)
            .map(|why| crate::tui::actions::unread_refused(&why)),
        Action::RemoveWorktree { .. } => {
            let branch = crate::machine::actions::worktree_branch_removed(stdout);
            Some(words::worktree_removed(machine, branch.as_deref()))
        }
        _ => None,
    }
}

/// The `workspace_id` (`w5`) of the worktree `worktree create` made, read off its envelope (the last line).
fn created(stdout: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stdout);
    let line = text.lines().rev().find(|line| !line.trim().is_empty())?;
    let reply: serde_json::Value = serde_json::from_str(line).ok()?;
    let id = reply["result"]["worktree"]["workspace_id"].as_str()?;
    let digits = id.strip_prefix('w')?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| id.to_string())
}

impl Feed<'_> {
    /// Sends the action of a row of a machine to that machine: the machine is the one the ids of the action
    /// name, resolved now, at the key. Its answer comes back through [`Feed::settle_remote`]. This Mac's hooks
    /// are never asked: nothing here reaches [`crate::tui::actions::exec`].
    pub(super) fn perform_remote(
        &mut self,
        app: &mut App,
        machine: &str,
        raw: &Action,
        action: &Action,
    ) {
        if self.remote.busy(machine) {
            app.toast(words::still_answering(machine));
            return;
        }
        if let Some(said) = app.away_words(machine) {
            app.toast(said);
            return;
        }
        let Some(found) = self.machines.iter().find(|m| m.name == machine).cloned() else {
            app.toast(words::no_such_machine(machine));
            return;
        };
        let command = command(&self.ssh, self.paths, &found, raw);
        let sessions = match action {
            Action::KillGroup { session } => app.group_size(session),
            _ => 1,
        };
        self.remote
            .send(app, machine, command, action, bound(raw, sessions));
    }

    /// Sends the ask of the picker `n` opened for another machine ([`App::take_far_ask`]): `session candidates
    /// --json` there, over its own worker, never on this thread. An ask still on its way answers this one too.
    /// What could not be sent is said in the picker.
    pub(super) fn ask_for_folders(&mut self, app: &mut App) {
        let Some(machine) = app.take_far_ask() else {
            return;
        };
        if self.remote.lists.busy(&machine) {
            // An ask still on its way answers this one too. One that was given up on holds the slot only until
            // its thread is over, and will never answer: this ask waits for the slot (it is put back).
            if self.remote.lists.given_up(&machine) {
                app.far_ask = Some(machine);
            }
            return;
        }
        let Some(found) = self.machines.iter().find(|m| m.name == machine).cloned() else {
            app.far_answered(&machine, FarAnswer::Said(words::no_such_machine(&machine)));
            return;
        };
        let argv = crate::machine::actions::candidates_argv();
        let command = command_of(&self.ssh, self.paths, &found, &argv);
        let begun = self.remote.lists.begin_keeping_stderr(
            &machine,
            0,
            command,
            FOLDERS_BOUND,
            app.wall_ms(),
        );
        if let Err(Refusal::NotRun(why)) = begun {
            app.far_answered(
                &machine,
                FarAnswer::Said(words::ssh_not_run(&machine, &why)),
            );
        }
    }

    /// Takes what the machines answered to the actions sent them, and goes in where an answer says to.
    pub(super) fn settle_remote(
        &mut self,
        app: &mut App,
        screen: &mut impl Lending,
    ) -> anyhow::Result<()> {
        self.ask_for_folders(app);
        for route in self.remote.settle(app) {
            self.go_by_route(app, screen, route)?;
        }
        Ok(())
    }
}

/// What a test puts in place of the ssh command: it is handed the verb's arguments and gives the command to
/// run (a `sh` script), so that no ssh is ever run. The one before is put back when its guard drops.
#[cfg(test)]
pub(super) mod seam {
    use std::cell::RefCell;
    use std::process::Command;

    type Make = Box<dyn Fn(&[String]) -> Command>;

    thread_local! {
        static MAKE: RefCell<Option<Make>> = const { RefCell::new(None) };
    }

    pub(super) fn command(argv: &[String]) -> Option<Command> {
        MAKE.with(|make| make.borrow().as_ref().map(|make| make(argv)))
    }

    /// Puts the seam that was in place back when it is dropped: bind it to a name, or the seam is gone at once.
    #[must_use = "the seam is put away when the guard is dropped: bind it to a name"]
    pub(super) struct Guard(Option<Make>);

    /// Puts `make` in place for this thread until the guard is dropped.
    #[must_use = "the seam is put away when the guard is dropped: bind it to a name"]
    pub(super) fn set(make: impl Fn(&[String]) -> Command + 'static) -> Guard {
        Guard(MAKE.with(|slot| slot.borrow_mut().replace(Box::new(make))))
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            let before = self.0.take();
            MAKE.with(|slot| *slot.borrow_mut() = before);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENVELOPE_GONE: &str =
        r#"{"id":"cli:pane:close","error":{"code":"not_found","message":"pane not found"}}"#;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    /// Waits (20 s) for `ready`, and panics with `what` when it never held.
    fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !ready() {
            assert!(Instant::now() < deadline, "{what} never happened");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Polls until `machine` has answered, and gives the answer.
    fn answer(actions: &mut RemoteActions) -> Finished {
        let mut got = None;
        wait_until("the verb answering", || {
            got = actions.poll(Instant::now()).pop();
            got.is_some()
        });
        got.unwrap()
    }

    fn pid_in(pidfile: &std::path::Path) -> i32 {
        std::fs::read_to_string(pidfile)
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0)
    }

    fn alive(pid: i32) -> bool {
        // SAFETY: signal 0 only asks whether the pid exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    /// Kills the pid a test's process wrote to its file, if a failed assert left it running: only while armed,
    /// and only if the pid's command line still names the process the test started (a number another process
    /// reused is left alone).
    struct KillPidIn {
        pidfile: std::path::PathBuf,
        far: &'static str,
        armed: bool,
    }

    impl KillPidIn {
        fn new(pidfile: std::path::PathBuf, far: &'static str) -> KillPidIn {
            KillPidIn {
                pidfile,
                far,
                armed: true,
            }
        }
    }

    impl Drop for KillPidIn {
        fn drop(&mut self) {
            let pid = pid_in(&self.pidfile);
            if !self.armed || pid <= 1 {
                return;
            }
            let command = Command::new("ps")
                .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
                .output()
                .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
                .unwrap_or_default();
            if command.contains(self.far) {
                // SAFETY: kill(2) takes two integers; the pid is the test's process, checked just now by its command.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }

    #[test]
    fn a_verb_that_ended_answers_with_its_token_and_its_machine_named_in_the_reply() {
        let mut actions = RemoteActions::default();
        let script = format!("printf '%s\\n' '{ENVELOPE_GONE}'; exit 1");
        assert!(actions.start("studio", 41, sh(&script), Duration::from_secs(20), 1_000));
        assert!(actions.busy("studio"));
        let got = answer(&mut actions);
        assert_eq!(
            (got.machine.as_str(), got.token, &got.reply),
            ("studio", 41, &Reply::Gone)
        );
        assert!(
            !got.stdout.is_empty(),
            "what the verb printed comes with the answer"
        );
        assert!(!actions.busy("studio"), "the slot is free once it answered");
        assert!(actions.is_idle());
        // And the machine takes another verb now.
        assert!(actions.start("studio", 42, sh("exit 0"), Duration::from_secs(20), 2_000));
        assert_eq!(answer(&mut actions).reply, Reply::Done);
    }

    #[test]
    fn a_second_verb_for_a_machine_in_flight_sends_nothing_and_another_machine_is_not_held() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second, other) = (
            dir.path().join("first"),
            dir.path().join("second"),
            dir.path().join("other"),
        );
        let mut guard = KillPidIn::new(first.clone(), "sleep 301");
        let mut actions = RemoteActions::default();
        let long = format!("echo $$ > '{}'; exec sleep 301", first.display());
        assert!(actions.start("studio", 1, sh(&long), Duration::from_secs(20), 0));
        wait_until("the first verb running", || pid_in(&first) > 0);
        // The second one for studio: refused, and what it would have run does not run.
        let marker = format!("touch '{}'", second.display());
        assert!(!actions.start("studio", 2, sh(&marker), Duration::from_secs(20), 10));
        // A verb for another machine runs at once.
        let elsewhere = format!("touch '{}'", other.display());
        assert!(actions.start("pi", 3, sh(&elsewhere), Duration::from_secs(20), 10));
        wait_until("the other machine's verb running", || other.exists());
        let got = answer(&mut actions);
        assert_eq!((got.machine.as_str(), got.token), ("pi", 3));
        assert!(
            actions.busy("studio"),
            "the first verb still holds its slot"
        );
        assert!(
            !second.exists(),
            "the refused verb ran (checked after the other machine's ran)"
        );
        drop(actions);
        guard.armed = false;
    }

    #[test]
    fn dropping_ends_the_ssh_of_a_verb_in_flight_by_its_pid() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let guard = KillPidIn::new(pidfile.clone(), "sleep 302");
        let mut actions = RemoteActions::default();
        let script = format!("echo $$ > '{}'; exec sleep 302", pidfile.display());
        // The thread looks every ten seconds: only Drop itself can end the child in time.
        let long = Duration::from_secs(10);
        assert!(
            actions
                .begin_with_look(
                    "studio",
                    1,
                    sh(&script),
                    Duration::from_secs(20),
                    0,
                    long,
                    0
                )
                .is_ok()
        );
        wait_until("the process writing its pid", || pid_in(&pidfile) > 0);
        let pid = pid_in(&pidfile);
        assert!(alive(pid), "positive half: it runs before the drop");
        drop(actions);
        // At once, with no wait: Drop kills and reaps the child itself, it does not leave it to its thread.
        // Mutants caught: Drop without `ender.end()`, and Drop that only sets the flag (`ender.set()`): the
        // thread would end the child at its next look, ten seconds away.
        assert!(!alive(pid), "the process {pid} outlived the app");
        let mut guard = guard;
        guard.armed = false;
    }

    #[test]
    fn a_verb_that_outlives_its_bound_is_ended_by_its_pid_and_answers_timed_out() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let mut guard = KillPidIn::new(pidfile.clone(), "sleep 303");
        let mut actions = RemoteActions::default();
        let script = format!("echo $$ > '{}'; exec sleep 303", pidfile.display());
        assert!(actions.start("studio", 7, sh(&script), Duration::from_secs(1), 0));
        wait_until("the process writing its pid", || pid_in(&pidfile) > 0);
        let pid = pid_in(&pidfile);
        let got = answer(&mut actions);
        assert_eq!(got.reply, Reply::TimedOut { secs: 1 });
        assert!(!alive(pid), "the process {pid} outlived its bound");
        guard.armed = false;
    }

    #[test]
    fn the_hint_comes_after_two_seconds_on_the_apps_clock_for_the_verb_waiting_longest() {
        let mut actions = RemoteActions::default();
        assert_eq!(actions.hint(10_000), None, "nothing in flight");
        assert!(actions.start(
            "studio",
            1,
            sh("exec sleep 304"),
            Duration::from_secs(20),
            10_000
        ));
        assert!(actions.start(
            "pi",
            2,
            sh("exec sleep 305"),
            Duration::from_secs(20),
            10_500
        ));
        assert_eq!(actions.hint(10_000), None);
        assert_eq!(actions.hint(11_999), None, "one millisecond short");
        assert_eq!(actions.hint(12_000), Some("waiting for studio".into()));
        assert_eq!(
            actions.hint(12_600),
            Some("waiting for studio".into()),
            "the longest wait names the machine"
        );
        assert!(hint_due(5, 2_005) && !hint_due(5, 2_004));
        assert!(!hint_due(9_000, 1_000), "a clock that went back is no wait");
    }

    #[test]
    fn a_thread_that_has_not_answered_after_the_bound_is_given_up_once_and_holds_its_slot() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let mut guard = KillPidIn::new(pidfile.clone(), "sleep 306");
        let mut actions = RemoteActions::default();
        let script = format!("echo $$ > '{}'; exec sleep 306", pidfile.display());
        // A bound of 100 s: the real time never reaches it, the clock the test hands to `poll` does. The
        // app's wall clock (the hint's, 0 here) plays no part.
        let before = Instant::now();
        assert!(actions.start("studio", 9, sh(&script), Duration::from_secs(100), 0));
        let after = Instant::now();
        wait_until("the process writing its pid", || pid_in(&pidfile) > 0);
        let pid = pid_in(&pidfile);
        assert!(
            actions
                .poll(before + Duration::from_millis(104_900))
                .is_empty(),
            "before bound plus slack"
        );
        let given_up = actions.poll(after + Duration::from_secs(105));
        assert_eq!(
            given_up,
            vec![Finished {
                machine: "studio".into(),
                token: 9,
                reply: Reply::TimedOut { secs: 100 },
                stdout: Vec::new()
            }]
        );
        assert_eq!(
            actions.hint(105_000),
            None,
            "a verb given up on is not waited for"
        );
        // The thread ends its ssh by the pid; the slot is free once it has said so, and nothing is said twice.
        wait_until("the slot freed", || {
            assert!(
                actions.poll(after + Duration::from_secs(106)).is_empty(),
                "said twice"
            );
            !actions.busy("studio")
        });
        assert!(!alive(pid), "the process {pid} outlived the give-up");
        guard.armed = false;
    }

    #[test]
    fn the_command_is_the_far_verb_over_ssh_and_none_for_an_action_without_one() {
        let ssh = Ssh {
            bin: "/nonexistent/ssh-for-the-test".into(),
        };
        let paths = Paths::rooted_at("/nonexistent/c".into(), "/nonexistent/s".into());
        let machine = Machine {
            name: "studio".into(),
            ssh: "studio-host".into(),
            taw: None,
        };
        let close = Action::KillPane { pane: "%16".into() };
        let made = command(&ssh, &paths, &machine, &close).expect("a verb");
        assert_eq!(made.get_program(), "/nonexistent/ssh-for-the-test");
        let line: Vec<String> = made
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(line.iter().any(|arg| arg == "studio-host"), "{line:?}");
        let said = line.join(" ");
        assert!(
            said.contains("pane") && said.contains("close") && said.contains("%16"),
            "{said}"
        );
        let bad = Action::KillPane {
            pane: "studio:%16".into(),
        };
        assert!(command(&ssh, &paths, &machine, &bad).is_none());
        let go = Action::Jump {
            session: "$1".into(),
            window: "@1".into(),
            pane: "%16".into(),
        };
        assert!(command(&ssh, &paths, &machine, &go).is_none());
    }

    #[test]
    fn the_test_seam_hands_the_verbs_arguments_to_a_command_of_the_test_and_is_put_away() {
        let ssh = Ssh {
            bin: "/nonexistent/ssh-for-the-test".into(),
        };
        let paths = Paths::rooted_at("/nonexistent/c".into(), "/nonexistent/s".into());
        let machine = Machine {
            name: "studio".into(),
            ssh: "studio-host".into(),
            taw: None,
        };
        let close = Action::KillPane { pane: "%16".into() };
        {
            let _guard =
                seam::set(|argv| sh(&format!("test '{}' = 'pane close %16'", argv.join(" "))));
            let made = command(&ssh, &paths, &machine, &close).unwrap();
            let mut actions = RemoteActions::default();
            assert!(actions.start("studio", 1, made, Duration::from_secs(20), 0));
            assert_eq!(answer(&mut actions).reply, Reply::Done);
        }
        let after = command(&ssh, &paths, &machine, &close).unwrap();
        assert_eq!(after.get_program(), "/nonexistent/ssh-for-the-test");
    }
}

#[cfg(test)]
mod rows_tests {
    //! The app acting on a machine's rows: a key on a live row to the verb that runs there and the answer back,
    //! through the real [`Feed`] over a stub tmux, with the seam handing the worker a `sh` that prints a far
    //! verb's envelope in place of ssh.

    use std::fs;
    use std::path::Path;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::*;
    use crate::cli::test_support::{Stub, stub_tmux};
    use crate::config::Config;
    use crate::tmux::Tmux;
    use crate::tui::app_screen::tests::{Unlent, feed_over, paths_in};
    use crate::tui::machines::tests::{NOW, app_over, depth_all, five_and_two, toast_of};
    use crate::tui::overlays::Overlay;
    use crate::tui::tree::Row;

    const CLOSED: &str = r#"{"id":"cli:pane:close","result":{"terminal_id":"%8","type":"ok"}}"#;
    const PRE_CLOSE: &str = r#"{"id":"cli:pane:close","error":{"code":"hook_refused","message":"pre-close hook echo uncommitted changes in ~/code/garden >&2; exit 1 failed (exit status: 1): uncommitted changes in ~/code/garden"}}"#;
    const GROUP: &str = r#"{"id":"cli:workspace:close","error":{"code":"workspace_group_close_required","message":"workspace '$4' has worktree workspaces still open: w2 (repo--feat-x); pass --group to close them together with it"}}"#;
    const DIRTY: &str = r#"{"id":"cli:worktree:remove","error":{"code":"worktree_dirty","message":"git failed (exit status: 128): contains modified or untracked files, use --force to delete it"}}"#;
    const NOT_A_REPO: &str = r#"{"id":"cli:worktree:create","error":{"code":"not_a_git_repo","message":"not_a_git_repo: '/home/studio/notes' is not inside a git repository"}}"#;
    const CREATED: &str = r#"{"id":"cli:worktree:create","result":{"worktree":{"workspace_id":"w7","session_name":"garden--feat-x","path":"/home/studio/co/garden--feat-x","branch":"feat-x"}}}"#;

    struct Rig {
        dir: tempfile::TempDir,
        tmux: Tmux,
        paths: Paths,
        cfg: Config,
    }

    impl Rig {
        fn new(hook: Option<&str>) -> Rig {
            let dir = tempfile::tempdir().unwrap();
            let (tmux, _) = stub_tmux(dir.path(), &Stub::default());
            let mut cfg = match hook {
                Some(command) => toml::from_str(&format!("[hooks]\npre_close = \"{command}\"\n"))
                    .expect("the test config parses"),
                None => Config::default(),
            };
            cfg.ui.depth = depth_all().ui.depth;
            let paths = paths_in(dir.path());
            Rig {
                dir,
                tmux,
                paths,
                cfg,
            }
        }

        fn feed(&self) -> Feed<'_> {
            let mut feed = feed_over(&self.tmux, &self.cfg, &self.paths);
            feed.machines = vec![Machine {
                name: "studio".into(),
                ssh: "studio".into(),
                taw: None,
            }];
            feed
        }

        fn app(&self) -> App<'_> {
            let mut app = app_over(&self.cfg, five_and_two("idle", true));
            app.enter_app_mode(None, None);
            app
        }

        fn path(&self, name: &str) -> std::path::PathBuf {
            self.dir.path().join(name)
        }

        /// The ssh of a verb on studio is a `sh` that records its argv (one word a line, appended to `argv.txt`)
        /// and then prints `line` and exits with `code`, or (`hang`) sleeps until it is ended.
        fn fake(&self, line: &str, code: i32, hang: bool) -> seam::Guard {
            fs::write(self.path("envelope.txt"), format!("{line}\n")).unwrap();
            let tail = if hang {
                "exec sleep 31".to_string()
            } else {
                format!("cat '{}'; exit {code}", self.path("envelope.txt").display())
            };
            let script = format!(
                r#"printf '%s\n' "$@" >> '{}'; {tail}"#,
                self.path("argv.txt").display()
            );
            seam::set(move |argv| {
                let mut command = Command::new("sh");
                command.arg("-c").arg(&script).arg("sh").args(argv);
                command
            })
        }

        /// [`Self::fake`] for a far command that prints nothing on its standard output, `said` on its standard
        /// error, and exits with `code`.
        fn fake_saying(&self, said: &str, code: i32) -> seam::Guard {
            fs::write(self.path("stderr.txt"), said).unwrap();
            let script = format!(
                r#"printf '%s\n' "$@" >> '{}'; cat '{}' >&2; exit {code}"#,
                self.path("argv.txt").display(),
                self.path("stderr.txt").display()
            );
            seam::set(move |argv| {
                let mut command = Command::new("sh");
                command.arg("-c").arg(&script).arg("sh").args(argv);
                command
            })
        }

        fn sent(&self) -> Vec<String> {
            fs::read_to_string(self.path("argv.txt"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }
    }

    fn press(app: &mut App, key: KeyCode) -> Option<Action> {
        app.on_key(KeyEvent::new(key, KeyModifiers::NONE))
    }

    fn type_in(app: &mut App, text: &str) {
        for c in text.chars() {
            let _ = press(app, KeyCode::Char(c));
        }
    }

    fn select(app: &mut App, id: &str) {
        app.sel = app
            .rows
            .rows
            .iter()
            .position(|row| match row {
                Row::Pane(p) => app.snap.panes[*p].pane_id == id,
                Row::Session(s) => app.snap.spaces[*s].session_id == id,
                _ => false,
            })
            .unwrap_or_else(|| panic!("no row {id}"));
    }

    fn send(feed: &mut Feed, app: &mut App, action: &Action) {
        feed.perform(Path::new("/nonexistent/taw"), app, &mut Unlent, action)
            .unwrap();
    }

    /// Settles until studio's verb has answered; the routes the answers made.
    fn answered(feed: &mut Feed, app: &mut App) -> Vec<Route> {
        answered_by(feed, app, "studio")
    }

    /// Settles until `machine`'s verb has answered; the routes the answers made.
    fn answered_by(feed: &mut Feed, app: &mut App, machine: &str) -> Vec<Route> {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut routes = Vec::new();
        while feed.remote.busy(machine) {
            assert!(
                Instant::now() < deadline,
                "no answer in 20 s; toast {:?}",
                toast_of(app)
            );
            routes.extend(feed.remote.settle(app));
            std::thread::sleep(Duration::from_millis(10));
        }
        routes.extend(feed.remote.settle(app));
        routes
    }

    fn question(app: &App) -> String {
        match &app.overlay {
            Overlay::Confirm(confirm) => confirm.message.clone(),
            _ => panic!("no question; toast {:?}", toast_of(app)),
        }
    }

    const MARKED_UNREAD: &str =
        r#"{"id":"cli:unseen","result":{"terminal_id":"%8","marked":true}}"#;
    const NO_TURN: &str = r#"{"id":"cli:unseen","result":{"terminal_id":"%8","marked":false,"reason":"it has not finished a turn"}}"#;
    const MARKED_READ: &str = r#"{"id":"cli:seen","result":{"terminal_id":"%8"}}"#;
    const OLD_TAW_UNSEEN_STDERR: &str = "error: unrecognized subcommand 'unseen'\n\n  tip: a similar subcommand exists: 'seen'\n\nUsage: taw [OPTIONS] <COMMAND>\n\nFor more information, try '--help'.\n";

    /// `u` on studio's idle agent sends `unseen` there with the row's own id, and says nothing when it is marked
    /// (the machine's next state draws the row done); a far verb that marks nothing gives its own reason; an older
    /// taw there (its clap does not know `unseen`) says to update it there.
    /// Mutation: `clap_refused_unseen` answers false, so the older taw reads as a bare status 2.
    #[test]
    fn u_on_a_live_idle_agent_runs_unseen_there_and_an_older_taw_says_to_update_it() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        // Studio's agent, done in the sample, looked at since.
        let mut snap = app.snap.clone();
        for agent in &mut snap.agents {
            if agent.pane_id == "studio:%8" {
                agent.state = Some(crate::store::AgentState::Idle);
            }
        }
        app.set_snapshot(snap);
        select(&mut app, "studio:%8");
        let action = press(&mut app, KeyCode::Char('u')).expect("u on an idle agent");
        assert_eq!(
            action,
            Action::MarkUnread {
                pane: "studio:%8".into()
            }
        );
        {
            let _marked = rig.fake(MARKED_UNREAD, 0, false);
            send(&mut feed, &mut app, &action);
            assert!(answered(&mut feed, &mut app).is_empty());
        }
        assert_eq!(rig.sent(), ["unseen", "%8"]);
        assert_eq!(toast_of(&app), None, "a mark that went through");
        {
            let _refused = rig.fake(NO_TURN, 0, false);
            send(&mut feed, &mut app, &action);
            let _ = answered(&mut feed, &mut app);
        }
        assert_eq!(
            toast_of(&app),
            Some(crate::tui::actions::unread_refused(
                crate::watch::state::UNSEEN_NO_TURN
            ))
        );
        {
            let _old = rig.fake_saying(OLD_TAW_UNSEEN_STDERR, 2);
            send(&mut feed, &mut app, &action);
            let _ = answered(&mut feed, &mut app);
        }
        assert_eq!(
            toast_of(&app),
            Some(words::update_taw_to_mark_unread("studio"))
        );
        assert_eq!(
            words::update_taw_to_mark_unread("studio"),
            "update taw on studio to mark agents unread there"
        );
    }

    /// `u` on studio's unseen done sends `seen` there with the row's own id, and says nothing.
    /// Mutation: `remote_argv` sends `unseen` for `MarkRead`.
    #[test]
    fn u_on_a_live_done_agent_runs_seen_there() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:%8");
        let action = press(&mut app, KeyCode::Char('u')).expect("u on a done agent");
        assert_eq!(
            action,
            Action::MarkRead {
                pane: "studio:%8".into()
            }
        );
        let _marked = rig.fake(MARKED_READ, 0, false);
        send(&mut feed, &mut app, &action);
        assert!(answered(&mut feed, &mut app).is_empty());
        assert_eq!(rig.sent(), ["seen", "%8"]);
        assert_eq!(toast_of(&app), None);
    }

    /// `x` on studio's pane asks with the machine named, `y` sends `pane close` with the row's own id, and the
    /// app says nothing of a close that went through.
    /// Mutation: the id sent keeps the machine's name (`unprefixed` returns the action as it is).
    #[test]
    fn x_then_y_on_a_live_row_sends_pane_close_with_the_rows_id() {
        let rig = Rig::new(None);
        let _fake = rig.fake(CLOSED, 0, false);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:%8");
        assert!(press(&mut app, KeyCode::Char('x')).is_none());
        assert_eq!(
            question(&app),
            "kill-pane studio \u{b7} photos:1 (codex)? It is the session's last pane, so the session closes with it."
        );
        let action = press(&mut app, KeyCode::Char('y')).expect("y runs the close");
        send(&mut feed, &mut app, &action);
        assert!(answered(&mut feed, &mut app).is_empty());
        assert_eq!(rig.sent(), ["pane", "close", "%8"]);
        assert_eq!(toast_of(&app), None);
    }

    /// A far hook that refuses is a toast in the hook's words, with the machine, and the row is still there.
    /// Mutation: `HookRefused` answers with `words::refused` instead of `words::hook_refused`.
    #[test]
    fn a_refusing_hook_is_a_toast_and_the_row_stays() {
        let rig = Rig::new(None);
        let _fake = rig.fake(PRE_CLOSE, 1, false);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:%8");
        let rows = app.rows.rows.len();
        send(
            &mut feed,
            &mut app,
            &Action::KillPane {
                pane: "studio:%8".into(),
            },
        );
        answered(&mut feed, &mut app);
        assert_eq!(
            toast_of(&app).as_deref(),
            Some("pre-close hook on studio: uncommitted changes in ~/code/garden")
        );
        assert_eq!(app.rows.rows.len(), rows);
        assert!(!app.overlay.is_open());
    }

    /// The group question names the machine and only `y` runs `--group`; a dirty worktree asks this Mac's own
    /// question, and only `y` sends `--force`.
    /// Mutation: the answer to a dirty worktree sends `force: false` again.
    #[test]
    fn the_group_and_the_dirty_questions_are_asked_and_y_sends_the_stronger_verb() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        let _guard = rig.fake(GROUP, 1, false);
        send(
            &mut feed,
            &mut app,
            &Action::KillWorkspace {
                session: "studio:$4".into(),
            },
        );
        answered(&mut feed, &mut app);
        assert_eq!(
            question(&app),
            "kill-session studio \u{b7} photos? It has worktree sessions open. Close them too?"
        );
        assert!(press(&mut app, KeyCode::Enter).is_none(), "Enter is no");
        assert!(!app.overlay.is_open());
        let _ = press(&mut app, KeyCode::Char('x'));
        assert_eq!(question(&app), "kill-session studio \u{b7} photos?");
        let _ = press(&mut app, KeyCode::Char('y'));
        drop(_guard);
        let _fake = rig.fake(DIRTY, 1, false);
        let mut record = crate::tui::fixtures::worktrees().remove(0);
        record.workspace_id = "studio:w5".into();
        record.branch = "feat-x".into();
        record.machine = Some(1);
        app.worktrees = vec![record];
        let remove = Action::RemoveWorktree {
            workspace: "studio:w5".into(),
            force: false,
        };
        send(&mut feed, &mut app, &remove);
        answered(&mut feed, &mut app);
        assert_eq!(
            question(&app),
            "git will not remove feat-x: it has modified or untracked files. remove anyway? uncommitted changes are lost"
        );
        let n = press(&mut app, KeyCode::Char('n'));
        assert!(n.is_none() && !app.overlay.is_open(), "n is no");
        send(&mut feed, &mut app, &remove);
        answered(&mut feed, &mut app);
        let forced = press(&mut app, KeyCode::Char('y')).expect("y answers");
        send(&mut feed, &mut app, &forced);
        answered(&mut feed, &mut app);
        let sent = rig.sent();
        assert_eq!(
            sent[sent.len() - 5..],
            ["worktree", "remove", "--workspace", "w5", "--force"],
            "{sent:?}"
        );
    }

    /// Renaming a machine's session is checked against that machine's sessions, not this Mac's: a name this Mac's
    /// sessions hold is free on studio, and a name another studio session holds is refused.
    /// Mutation: `RenameSession` filters on `machine.is_none()` again.
    #[test]
    fn a_machines_session_is_renamed_against_that_machines_names() {
        let rig = Rig::new(None);
        let mut app = rig.app();
        let local = app
            .snap
            .spaces
            .iter()
            .find(|s| s.machine.is_none())
            .expect("a local session")
            .session_name
            .clone();
        select(&mut app, "studio:$4");
        assert!(press(&mut app, KeyCode::Char('r')).is_none());
        for _ in 0.."photos".len() {
            let _ = press(&mut app, KeyCode::Backspace);
        }
        type_in(&mut app, &local);
        let action = press(&mut app, KeyCode::Enter);
        assert_eq!(
            action,
            Some(Action::RenameWorkspace {
                session: "studio:$4".into(),
                name: local
            }),
            "toast {:?}",
            toast_of(&app)
        );
    }

    /// A running worktree session on studio, cut from `photos` (`$4`): the list then knows the session the
    /// group close takes with it. Built here, from the fixtures the rows tests already use.
    fn with_a_worktree_session(app: &mut App) {
        let photos = app
            .snap
            .spaces
            .iter()
            .find(|s| s.session_id == "studio:$4")
            .expect("studio's photos")
            .clone();
        let mut linked = photos.clone();
        linked.session_id = "studio:$11".into();
        linked.session_name = "photos--feat-x".into();
        linked.session_path = "/home/pi/photos--feat-x".into();
        let record = crate::session::worktree::WorktreeRecord {
            workspace_id: "w11".into(),
            session_name: "photos--feat-x".into(),
            path: "/home/pi/photos--feat-x".into(),
            branch: "feat-x".into(),
            base: None,
            repo_root: photos.session_path.clone(),
            source_workspace_id: "w4".into(),
            created_unix_ms: 0,
            machine: photos.machine,
            real_path: None,
            real_repo_root: None,
        };
        app.snap.spaces.push(linked);
        // The machine sends a worktree one of its sessions runs beside its closed ones, never among them.
        app.snap.open_worktrees = vec![record];
    }

    /// `x` on a machine's session with worktree sessions open asks only the strict group question, naming the
    /// machine: no "close only this session" (the far verb would refuse it), `n` and Enter are no, and `y` sends
    /// `--group`.
    /// Mutation: the question is `Confirm::choice` again (Enter then closes just the session), or `y` sends
    /// `KillWorkspace` (no `--group` on the wire).
    #[test]
    fn x_on_a_machines_session_with_worktree_sessions_asks_only_the_group_question() {
        let rig = Rig::new(None);
        let _fake = rig.fake(CLOSED, 0, false);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        with_a_worktree_session(&mut app);
        select(&mut app, "studio:$4");
        for answer in [KeyCode::Enter, KeyCode::Char('n')] {
            assert!(press(&mut app, KeyCode::Char('x')).is_none());
            assert_eq!(
                question(&app),
                "kill-session studio \u{b7} photos? It has 1 worktree session open (photos--feat-x). Close them too?"
            );
            assert!(
                press(&mut app, answer).is_none(),
                "{answer:?} is no, never a local close"
            );
            assert!(!app.overlay.is_open());
        }
        assert!(rig.sent().is_empty(), "{:?}", rig.sent());
        let _ = press(&mut app, KeyCode::Char('x'));
        let action = press(&mut app, KeyCode::Char('y')).expect("y runs the group close");
        send(&mut feed, &mut app, &action);
        answered(&mut feed, &mut app);
        assert_eq!(rig.sent(), ["workspace", "close", "$4", "--group"]);
    }

    /// `x` on the last pane of a machine's session with worktree sessions open asks the strict group question
    /// too, in the pane's words: `n` and Enter send nothing, `y` sends `--group` once.
    /// Mutation: the pane branch asks no group question on a machine (the plain pane question follows).
    #[test]
    fn x_on_a_machines_last_pane_with_worktree_sessions_asks_only_the_group_question() {
        let rig = Rig::new(None);
        let _fake = rig.fake(CLOSED, 0, false);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        with_a_worktree_session(&mut app);
        select(&mut app, "studio:%8");
        let asked = words::group_close_named(
            "kill-pane studio \u{b7} photos:1 (codex)? It is the session's last pane, so the session closes with it.",
            &["photos--feat-x"],
        );
        for answer in [KeyCode::Enter, KeyCode::Char('n')] {
            assert!(press(&mut app, KeyCode::Char('x')).is_none());
            assert_eq!(question(&app), asked);
            assert!(
                press(&mut app, answer).is_none(),
                "{answer:?} is no, never a pane close"
            );
            assert!(!app.overlay.is_open());
        }
        assert!(rig.sent().is_empty(), "{:?}", rig.sent());
        let _ = press(&mut app, KeyCode::Char('x'));
        let action = press(&mut app, KeyCode::Char('y')).expect("y runs the group close");
        send(&mut feed, &mut app, &action);
        answered(&mut feed, &mut app);
        assert_eq!(rig.sent(), ["workspace", "close", "$4", "--group"]);
    }

    /// A worktree session cut from a closed worktree of the machine's session is in the group: the closed record
    /// is namespaced for the list (`studio:w9`) and the record cut from its session names it as the machine does
    /// (`w9`), so the chain is followed in the machine's ids. `x` on photos names the open `photos--a--b`.
    /// Mutation: `linked_sessions_of` keeps the closed record's namespaced id (the chain is cut, no group question).
    #[test]
    fn x_on_a_machines_session_follows_the_chain_through_a_closed_worktree() {
        let rig = Rig::new(None);
        let mut app = rig.app();
        let photos = app
            .snap
            .spaces
            .iter()
            .find(|s| s.session_id == "studio:$4")
            .expect("studio's photos")
            .clone();
        let record = |name: &str, id: &str, from: &str, root: &str, path: &str| {
            crate::session::worktree::WorktreeRecord {
                workspace_id: id.into(),
                session_name: name.into(),
                path: path.into(),
                branch: name.into(),
                base: None,
                repo_root: root.into(),
                source_workspace_id: from.into(),
                created_unix_ms: 0,
                machine: photos.machine,
                real_path: None,
                real_repo_root: None,
            }
        };
        let root = photos.session_path.to_string_lossy().to_string();
        // Closed, cut from photos (`w4`); as the list holds it, its id is namespaced.
        app.worktrees = vec![record(
            "photos--a",
            "studio:w9",
            "w4",
            &root,
            "/home/pi/photos--a",
        )];
        // Open, cut from the session `photos--a` had (`w9`), as the machine sends it.
        app.snap.open_worktrees = vec![record(
            "photos--a--b",
            "w11",
            "w9",
            "/home/pi/photos--a",
            "/home/pi/photos--a--b",
        )];
        let mut open = photos.clone();
        open.session_id = "studio:$11".into();
        open.session_name = "photos--a--b".into();
        open.session_path = "/home/pi/photos--a--b".into();
        app.snap.spaces.push(open);
        select(&mut app, "studio:$4");
        assert!(press(&mut app, KeyCode::Char('x')).is_none());
        assert_eq!(
            question(&app),
            words::group_close_named("kill-session studio \u{b7} photos?", &["photos--a--b"])
        );
    }

    /// The group question is answered with `y` whether the list knows the worktree sessions (the question names
    /// them, and `y` sends `--group`) or not and only the far side's `workspace_group_close_required` told of
    /// them (the question says they are unseen, and `y` sends `--group` all the same).
    /// Mutation: `ask_group_close` builds its answer as `KillWorkspace` (the second case sends no `--group`).
    #[test]
    fn y_to_the_group_question_sends_group_whether_or_not_the_list_knows_the_sessions() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        with_a_worktree_session(&mut app);
        select(&mut app, "studio:$4");
        let _fake = rig.fake(CLOSED, 0, false);
        let _ = press(&mut app, KeyCode::Char('x'));
        let known = press(&mut app, KeyCode::Char('y')).expect("y answers");
        send(&mut feed, &mut app, &known);
        answered(&mut feed, &mut app);
        assert_eq!(rig.sent(), ["workspace", "close", "$4", "--group"]);
        drop(_fake);
        // The list does not know the sessions: a plain close is sent, and the far side asks for the group.
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        let _fake = rig.fake(GROUP, 1, false);
        let plain = press(&mut app, KeyCode::Char('x'));
        assert!(plain.is_none() && question(&app) == "kill-session studio \u{b7} photos?");
        let close = press(&mut app, KeyCode::Char('y')).expect("y closes the one session");
        assert!(matches!(close, Action::KillWorkspace { .. }), "{close:?}");
        send(&mut feed, &mut app, &close);
        answered(&mut feed, &mut app);
        assert!(question(&app).starts_with("kill-session studio \u{b7} photos? "));
        let before = rig.sent().len();
        let _fake2 = rig.fake(CLOSED, 0, false);
        let group = press(&mut app, KeyCode::Char('y')).expect("y answers the far side's question");
        send(&mut feed, &mut app, &group);
        answered(&mut feed, &mut app);
        let sent = rig.sent();
        assert_eq!(
            sent[before..],
            ["workspace", "close", "$4", "--group"],
            "{sent:?}"
        );
    }

    /// The count in the toast of a group close is the far reply's (`worktree_workspace_ids`), not the list's: a
    /// list that knows nothing (the far side asked for the group) and a reply naming one id says one, a reply
    /// naming two says two even where the list knows one.
    /// Mutation: `done_words` takes the count from the list again (the first two cases say 0 and the last 1).
    #[test]
    fn the_group_close_toast_counts_the_sessions_the_far_reply_names() {
        let rig = Rig::new(None);
        let group = Action::KillGroup {
            session: "studio:$4".into(),
        };
        let reply = |ids: &str| {
            format!(
                r#"{{"id":"cli:workspace:close","result":{{"workspace_id":"w4","worktree_workspace_ids":{ids}}}}}"#
            )
        };
        let cases: [(bool, &str, &str); 3] = [
            (false, r#"["w11"]"#, "1 worktree session"),
            (false, r#"["w11","w12"]"#, "2 worktree sessions"),
            (true, r#"["w11","w12"]"#, "2 worktree sessions"),
        ];
        for (list_knows, ids, count) in cases {
            let (mut feed, mut app) = (rig.feed(), rig.app());
            if list_knows {
                with_a_worktree_session(&mut app);
            }
            select(&mut app, "studio:$4");
            let _fake = rig.fake(&reply(ids), 0, false);
            send(&mut feed, &mut app, &group);
            answered(&mut feed, &mut app);
            assert_eq!(
                toast_of(&app),
                Some(format!("closed studio \u{b7} photos and its {count}")),
                "list knows {list_knows}, reply {ids}"
            );
        }
    }

    /// Renaming a machine's agent is checked against that machine's agent names, not this Mac's: a name only a
    /// local agent holds is free on studio, and a name another studio agent holds is refused in the usual words.
    /// Mutation: `check_unique_by` filters on `machine.is_none()` again (the first name is then refused).
    #[test]
    fn a_machines_agent_is_renamed_against_that_machines_names() {
        let rig = Rig::new(None);
        let mut app = rig.app();
        let on_studio = |a: &crate::tui::data::AgentRow| a.machine == Some(0);
        let other = app
            .snap
            .agents
            .iter()
            .position(|a| on_studio(a) && a.pane_id != "studio:%8")
            .expect("another agent on studio");
        let local = app
            .snap
            .agents
            .iter()
            .position(|a| a.machine.is_none())
            .expect("a local agent");
        app.snap.agents[other].name = Some("scout".into());
        app.snap.agents[local].name = Some("mine".into());
        let ask = |app: &mut App, name: &str| {
            select(app, "studio:%8");
            let _ = press(app, KeyCode::Char('r'));
            let _ = press(app, KeyCode::Char('a'));
            assert!(
                matches!(app.overlay, Overlay::Prompt(_)),
                "toast {:?}",
                toast_of(app)
            );
            type_in(app, name);
            press(app, KeyCode::Enter)
        };
        assert_eq!(
            ask(&mut app, "mine"),
            Some(Action::RenameAgent {
                pane: "studio:%8".into(),
                name: "mine".into()
            }),
            "toast {:?}",
            toast_of(&app)
        );
        app.overlay = Overlay::None;
        assert!(ask(&mut app, "scout").is_none());
        assert!(
            matches!(&app.overlay, Overlay::Prompt(p) if p.error.as_deref() == Some("another agent is already named 'scout'")),
            "{:?}",
            toast_of(&app)
        );
    }

    /// A second action on a machine that is still answering sends nothing and says so.
    /// The check is [`Feed::perform_remote`]'s alone (it comes first; the worker's own refusal is silent).
    /// Mutation: `perform_remote` stops checking `busy` (the toast is then not said and this fails).
    #[test]
    fn a_second_action_on_the_same_machine_says_it_is_still_answering() {
        let rig = Rig::new(None);
        let _fake = rig.fake("{}", 0, true);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:%8");
        let close = Action::KillPane {
            pane: "studio:%8".into(),
        };
        send(&mut feed, &mut app, &close);
        assert!(feed.remote.busy("studio"));
        let first = rig.sent();
        send(&mut feed, &mut app, &close);
        assert_eq!(
            toast_of(&app).as_deref(),
            Some("studio is still answering the last action")
        );
        assert_eq!(rig.sent(), first, "nothing more was sent");
    }

    /// An answer whose token is not the one sent, or that comes after the cursor moved, changes only the toast.
    /// Mutation: `settle` stops comparing the token (`sent.token == done.token`).
    #[test]
    fn a_stale_answer_changes_only_the_toast() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        let remove = Action::RemoveWorktree {
            workspace: "studio:w5".into(),
            force: false,
        };
        // The cursor moved before the machine answered.
        let _fake = rig.fake(DIRTY, 1, false);
        select(&mut app, "studio:%8");
        send(&mut feed, &mut app, &remove);
        select(&mut app, "studio:$4");
        answered(&mut feed, &mut app);
        assert!(!app.overlay.is_open());
        assert_eq!(
            toast_of(&app).as_deref(),
            Some("studio answered after the list changed; look again before trying once more")
        );
        // The token is not the one sent.
        app.toast("");
        send(&mut feed, &mut app, &remove);
        feed.remote.pending.get_mut("studio").unwrap().token += 1;
        answered(&mut feed, &mut app);
        assert!(!app.overlay.is_open());
        assert_eq!(
            toast_of(&app).as_deref(),
            Some("studio answered after the list changed; look again before trying once more")
        );
    }

    /// Two seconds after a verb began, on the app's own clock, the hint line says it is waiting; a second
    /// before, it says nothing.
    /// Mutation: `settle` stops asking the worker for its hint.
    #[test]
    fn the_hint_comes_after_two_seconds_on_the_fixed_clock() {
        let rig = Rig::new(None);
        let _fake = rig.fake("{}", 0, true);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:%8");
        send(
            &mut feed,
            &mut app,
            &Action::KillPane {
                pane: "studio:%8".into(),
            },
        );
        app.clock_ms = Some(NOW + 1_999);
        assert!(feed.remote.settle(&mut app).is_empty());
        assert_eq!(toast_of(&app), None);
        app.clock_ms = Some(NOW + 2_000);
        assert!(feed.remote.settle(&mut app).is_empty());
        assert_eq!(toast_of(&app).as_deref(), Some("waiting for studio"));
    }

    /// The hint is said once per verb, and never over another toast: a busy toast survives the two-second mark,
    /// the hint waits for an empty slot, and once said it is not said again.
    /// Mutation: `take_hint` does not mark the verb as hinted (it comes back), or `settle` drops the
    /// `live_toast().is_none()` check (the busy toast is overwritten).
    #[test]
    fn the_hint_is_said_once_and_never_over_another_toast() {
        let rig = Rig::new(None);
        let _fake = rig.fake("{}", 0, true);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:%8");
        let close = Action::KillPane {
            pane: "studio:%8".into(),
        };
        send(&mut feed, &mut app, &close);
        send(&mut feed, &mut app, &close);
        let busy = "studio is still answering the last action";
        assert_eq!(toast_of(&app).as_deref(), Some(busy));
        app.clock_ms = Some(NOW + 2_500);
        for _ in 0..3 {
            assert!(feed.remote.settle(&mut app).is_empty());
            assert_eq!(toast_of(&app).as_deref(), Some(busy), "the hint waits");
        }
        app.toast = None;
        assert!(feed.remote.settle(&mut app).is_empty());
        assert_eq!(toast_of(&app).as_deref(), Some("waiting for studio"));
        app.toast = None;
        app.clock_ms = Some(NOW + 3_000);
        assert!(feed.remote.settle(&mut app).is_empty());
        assert_eq!(toast_of(&app), None, "said once, not again");
    }

    /// A verb that ran says what the popup says of its own: a group close, an agent rename and a worktree removal
    /// have a toast (the machine named where the popup names the session); a pane close says nothing.
    /// Mutation: `done_words` returns `None` for `KillGroup`.
    #[test]
    fn a_verb_that_ran_says_what_the_popup_says_of_its_own() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        with_a_worktree_session(&mut app);
        select(&mut app, "studio:$4");
        assert_eq!(app.group_size("studio:$4"), 2, "the list knows one");
        let _fake = rig.fake(CLOSED, 0, false);
        send(
            &mut feed,
            &mut app,
            &Action::KillGroup {
                session: "studio:$4".into(),
            },
        );
        answered(&mut feed, &mut app);
        // A reply that names no ids: the list's count (one) is the fallback.
        assert_eq!(
            toast_of(&app).as_deref(),
            Some("closed studio \u{b7} photos and its 1 worktree session")
        );
        select(&mut app, "studio:%8");
        send(
            &mut feed,
            &mut app,
            &Action::RenameAgent {
                pane: "studio:%8".into(),
                name: "scribe".into(),
            },
        );
        answered(&mut feed, &mut app);
        assert_eq!(
            toast_of(&app),
            Some(crate::tui::actions::agent_renamed_toast("scribe"))
        );
        drop(_fake);
        let _fake = rig.fake(
            r#"{"id":"cli:worktree:remove","result":{"worktree":{"workspace_id":"w5","branch":"feat-x"}}}"#,
            0,
            false,
        );
        send(
            &mut feed,
            &mut app,
            &Action::RemoveWorktree {
                workspace: "studio:w5".into(),
                force: false,
            },
        );
        answered(&mut feed, &mut app);
        assert_eq!(
            toast_of(&app).as_deref(),
            Some("removed worktree feat-x on studio")
        );
    }

    /// A worktree made after the cursor moved is not silent: it says the worktree is there and where Enter goes.
    /// Mutation: the stale `Done` arm says nothing for `NewWorktree`.
    #[test]
    fn a_worktree_made_after_the_cursor_moved_says_so_and_goes_nowhere() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        let _fake = rig.fake(CREATED, 0, false);
        send(
            &mut feed,
            &mut app,
            &Action::NewWorktree {
                workspace: "studio:$4".into(),
                branch: "feat-x".into(),
            },
        );
        select(&mut app, "studio:%8");
        assert!(answered(&mut feed, &mut app).is_empty(), "no go-in");
        assert_eq!(
            toast_of(&app).as_deref(),
            Some("worktree made on studio: Enter on its row goes in")
        );
    }

    /// `w` asks for a branch, sends `worktree create ... --no-focus`, says it is opening, and on the answer goes
    /// in by the worktree's `workspace_id` (the route Enter on a closed worktree takes). A refusal opens nothing.
    /// Mutation: `created` reads another field (`session_name`).
    #[test]
    fn a_new_worktree_is_created_on_the_machine_and_gone_in_by_its_workspace_id() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        assert!(press(&mut app, KeyCode::Char('w')).is_none());
        type_in(&mut app, "feat-x");
        let action = press(&mut app, KeyCode::Enter).expect("the branch is the answer");
        let guard = rig.fake(CREATED, 0, false);
        send(&mut feed, &mut app, &action);
        assert_eq!(
            toast_of(&app).as_deref(),
            Some("opening worktree on studio")
        );
        let routes = answered(&mut feed, &mut app);
        assert_eq!(
            routes,
            [Route::OpenFirst {
                machine: "studio".into(),
                workspace: "w7".into()
            }]
        );
        assert_eq!(
            rig.sent(),
            [
                "worktree",
                "create",
                "--workspace",
                "$4",
                "--branch",
                "feat-x",
                "--no-focus"
            ]
        );
        drop(guard);
        let _fake = rig.fake(NOT_A_REPO, 1, false);
        send(&mut feed, &mut app, &action);
        assert!(answered(&mut feed, &mut app).is_empty(), "nothing opens");
        assert!(
            toast_of(&app)
                .unwrap()
                .starts_with("studio: not_a_git_repo")
        );
    }

    const OPENED: &str = r#"{"id":"cli:open","result":{"type":"session_open","session":"garden","created":true,"collision":null,"switched":false,"dir":"/home/studio/code/garden"}}"#;
    const NO_DIR: &str = r#"{"id":"cli:open","error":{"code":"not_found","message":"no directory matches nothing-like-it"}}"#;

    const FOLDERS: &str = r#"{"id":"cli:session:candidates","result":{"type":"session_candidates","candidates":[{"kind":"session","name":"~/code/garden","dir":"/home/studio/code/garden","session":"garden"},{"kind":"zoxide","name":"~/web","dir":"/home/studio/web"},{"kind":"project","name":"~/proj/app","dir":"/home/studio/proj/app"}]}}"#;
    const FOLDERS_LATER: &str = r#"{"id":"cli:session:candidates","result":{"type":"session_candidates","candidates":[{"kind":"zoxide","name":"~/notes","dir":"/home/studio/notes"},{"kind":"project","name":"~/proj/apple","dir":"/home/studio/proj/apple"},{"kind":"zoxide","name":"~/web","dir":"/home/studio/web"}]}}"#;
    /// What taw 0.1.2 (master's release build, run under `env -i` with a scratch HOME) prints on its standard
    /// error for `session candidates --json`, with exit status 2 and nothing on its standard output.
    const OLD_TAW_CANDIDATES_STDERR: &str = "error: unrecognized subcommand 'candidates'\n\nUsage: taw session [OPTIONS] <COMMAND>\n\nFor more information, try '--help'.\n";

    /// The open picker's far state: whose it is, the names it lists, whether it is asking, its far error.
    fn far_state(app: &App) -> (String, Vec<String>, bool, Option<String>) {
        match &app.overlay {
            Overlay::Project(picker) => {
                let far = picker.far.as_ref().expect("another machine's picker");
                (
                    far.machine.clone(),
                    picker.candidates.iter().map(|c| c.path.clone()).collect(),
                    far.asking,
                    far.said.clone(),
                )
            }
            other => panic!("no picker: {other:?}; toast {:?}", toast_of(app)),
        }
    }

    /// Sends the ask `n` made and settles until studio's picker has its answer.
    fn folders_answered(feed: &mut Feed, app: &mut App) {
        feed.ask_for_folders(app);
        let deadline = Instant::now() + Duration::from_secs(20);
        while feed.remote.listing("studio") {
            assert!(Instant::now() < deadline, "no folders in 20 s");
            let _ = feed.remote.settle(app);
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = feed.remote.settle(app);
    }

    /// `n` on a session row of studio, its header line and its empty-machine row: studio's picker at once, asking
    /// studio, with nothing sent from the key itself; the answer, `session candidates --json` asked over the
    /// worker, fills it. Esc closes it.
    /// Mutation: `n` opens the prompt for a machine's row (`new_session` as step 1 had it).
    #[test]
    fn n_on_a_machines_row_opens_that_machines_picker_and_its_answer_fills_it() {
        let rig = Rig::new(None);
        let _fake = rig.fake(FOLDERS, 0, false);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        assert!(press(&mut app, KeyCode::Char('n')).is_none());
        assert_eq!(
            far_state(&app),
            ("studio".to_string(), Vec::new(), true, None),
            "at once, asking"
        );
        assert!(rig.sent().is_empty(), "the key sends nothing itself");
        folders_answered(&mut feed, &mut app);
        assert_eq!(rig.sent(), ["session", "candidates", "--json"]);
        assert_eq!(
            far_state(&app),
            (
                "studio".to_string(),
                vec!["~/code/garden".into(), "~/web".into(), "~/proj/app".into()],
                false,
                None
            )
        );
        let _ = press(&mut app, KeyCode::Esc);
        assert!(matches!(app.overlay, Overlay::None), "Esc closes it");
        // The header line and the empty-machine row of the machine aim at it too.
        for row in [Row::Machine(Some(0)), Row::NoSession(0)] {
            app.rows.rows.push(row);
            app.sel = app.rows.rows.len() - 1;
            let _ = press(&mut app, KeyCode::Char('n'));
            assert_eq!(
                far_picker_of(&app).as_deref(),
                Some("studio"),
                "{:?}",
                toast_of(&app)
            );
            let _ = press(&mut app, KeyCode::Esc);
        }
    }

    /// A second `n` shows the list kept from the first answer at once, still asking, and the next answer replaces
    /// it: what is typed stays, and the cursor stays on the same folder.
    /// Mutation: the kept list is not shown (`open_far_picker` gives the picker no folders).
    #[test]
    fn a_second_n_shows_the_kept_list_at_once_and_the_next_answer_replaces_it() {
        let rig = Rig::new(None);
        let first = rig.fake(FOLDERS, 0, false);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        let _ = press(&mut app, KeyCode::Char('n'));
        folders_answered(&mut feed, &mut app);
        let _ = press(&mut app, KeyCode::Esc);
        drop(first);
        let _later = rig.fake(FOLDERS_LATER, 0, false);
        let _ = press(&mut app, KeyCode::Char('n'));
        let (_, kept, asking, _) = far_state(&app);
        assert_eq!(
            kept,
            ["~/code/garden", "~/web", "~/proj/app"],
            "kept, at once"
        );
        assert!(asking, "and asking again");
        type_in(&mut app, "ap");
        app.refresh_project_picker();
        let (_, filtered, _, _) = far_state(&app);
        assert_eq!(
            filtered,
            ["~/proj/app"],
            "the picker's own filter, on the far list"
        );
        let _ = press(&mut app, KeyCode::Backspace);
        let _ = press(&mut app, KeyCode::Backspace);
        app.refresh_project_picker();
        let _ = press(&mut app, KeyCode::Down);
        folders_answered(&mut feed, &mut app);
        let (_, replaced, asking, _) = far_state(&app);
        assert!(!asking);
        assert_eq!(replaced, ["~/notes", "~/proj/apple", "~/web"], "replaced");
        match &app.overlay {
            Overlay::Project(picker) => {
                assert_eq!(picker.sel, 2, "the cursor stays on ~/web");
            }
            other => panic!("{other:?}"),
        }
        // What is typed stays when the answer comes, and filters the new list.
        let _ = press(&mut app, KeyCode::Esc);
        let _ = press(&mut app, KeyCode::Char('n'));
        type_in(&mut app, "ot");
        folders_answered(&mut feed, &mut app);
        match &app.overlay {
            Overlay::Project(picker) => {
                assert_eq!(picker.input.value(), "ot", "the typed filter stays");
                assert_eq!(far_state(&app).1, ["~/notes"]);
            }
            other => panic!("{other:?}"),
        }
    }

    /// Enter on a listed folder gives step 1's action with that folder's own path, and the far argv is `open
    /// --json --no-switch -- <dir>`; Enter on typed text that matches none gives the text as the term.
    /// Mutation: Enter sends the folder's tilde name, not its dir.
    #[test]
    fn enter_in_the_far_picker_sends_the_folder_or_the_typed_term() {
        let rig = Rig::new(None);
        let lists = rig.fake(FOLDERS, 0, false);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        let _ = press(&mut app, KeyCode::Char('n'));
        folders_answered(&mut feed, &mut app);
        let _ = press(&mut app, KeyCode::Down);
        let action = press(&mut app, KeyCode::Enter).expect("Enter on ~/web");
        assert_eq!(
            action,
            Action::NewRemoteSession {
                machine: "studio".into(),
                term: "/home/studio/web".into(),
                exact: true,
            }
        );
        drop(lists);
        let _open = rig.fake(OPENED, 0, false);
        send(&mut feed, &mut app, &action);
        let _ = answered(&mut feed, &mut app);
        assert_eq!(
            rig.sent()[3..],
            ["open", "--json", "--no-switch", "--", "/home/studio/web"]
        );
        let _ = press(&mut app, KeyCode::Char('n'));
        type_in(&mut app, "zzqq");
        app.refresh_project_picker();
        assert!(far_state(&app).1.is_empty(), "nothing matches");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Action::NewRemoteSession {
                machine: "studio".into(),
                term: "zzqq".into(),
                exact: false,
            })
        );
    }

    /// Enter on a listed folder sends that folder exactly: two spaces in a row, a tab, quotes, a dash, non-ASCII and
    /// a path of over 256 characters reach the far argv unchanged; typed `code api` still goes as two words.
    /// Mutation: the exact path is split on white space (`split_whitespace` on it).
    #[test]
    fn enter_on_a_listed_folder_reaches_the_far_argv_exactly() {
        let long = format!("/home/studio/{}", "d".repeat(300));
        let dirs = [
            "/home/studio/my  notes".to_string(),
            "/home/studio/tab\there".to_string(),
            "/home/studio/it's \"q\"".to_string(),
            "/home/studio/--dash".to_string(),
            "/home/studio/caf\u{e9} \u{4e2d}".to_string(),
            long,
        ];
        let rows: Vec<serde_json::Value> = dirs
            .iter()
            .enumerate()
            .map(|(i, dir)| serde_json::json!({"kind": "zoxide", "name": format!("~/f{i}"), "dir": dir}))
            .collect();
        let envelope = serde_json::json!({"id": "cli:session:candidates", "result": {"type": "session_candidates", "candidates": rows}})
            .to_string();
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        for (at, dir) in dirs.iter().enumerate() {
            let lists = rig.fake(&envelope, 0, false);
            let _ = press(&mut app, KeyCode::Char('n'));
            folders_answered(&mut feed, &mut app);
            for _ in 0..at {
                let _ = press(&mut app, KeyCode::Down);
            }
            let action = press(&mut app, KeyCode::Enter).expect("Enter on the folder");
            drop(lists);
            let _open = rig.fake(OPENED, 0, false);
            send(&mut feed, &mut app, &action);
            let _ = answered(&mut feed, &mut app);
            let sent = rig.sent();
            assert_eq!(
                sent[sent.len() - 5..],
                ["open", "--json", "--no-switch", "--", dir.as_str()],
                "folder {at}"
            );
        }
        let _ = press(&mut app, KeyCode::Char('n'));
        type_in(&mut app, "code api");
        app.refresh_project_picker();
        let action = press(&mut app, KeyCode::Enter).expect("typed text");
        let _open = rig.fake(OPENED, 0, false);
        send(&mut feed, &mut app, &action);
        let _ = answered(&mut feed, &mut app);
        let sent = rig.sent();
        assert_eq!(
            sent[sent.len() - 6..],
            ["open", "--json", "--no-switch", "--", "code", "api"]
        );
    }

    /// An older taw there (its own clap's error for `session candidates`) closes the picker and says to update
    /// it there at once, in the words step 1 says them; any other far error is shown in the picker in its own
    /// words, and Enter on typed text still works.
    /// Mutation: the old taw's error is not recognised (`clap_refused_candidates` answers false).
    #[test]
    fn an_old_taw_closes_the_far_picker_and_says_to_update_it_and_a_far_error_shows_its_words() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        {
            let _old = rig.fake_saying(OLD_TAW_CANDIDATES_STDERR, 2);
            let _ = press(&mut app, KeyCode::Char('n'));
            type_in(&mut app, "web");
            assert_eq!(far_picker_of(&app).as_deref(), Some("studio"), "the picker");
            folders_answered(&mut feed, &mut app);
        }
        assert!(!app.overlay.is_open(), "the picker is closed");
        assert_eq!(
            toast_of(&app),
            Some(words::update_taw_to_make_sessions("studio"))
        );
        // The mark of an older taw is kept for the run (a test of its own): this part asks a taw that answers.
        app.far_old.clear();
        let _refused = rig.fake(
            r#"{"id":"cli:session:candidates","error":{"code":"internal","message":"zoxide database is locked"}}"#,
            1,
            false,
        );
        let _ = press(&mut app, KeyCode::Char('n'));
        folders_answered(&mut feed, &mut app);
        let (_, _, asking, said) = far_state(&app);
        assert!(!asking);
        assert_eq!(
            said.as_deref(),
            Some(words::refused("studio", "zoxide database is locked").as_str())
        );
        type_in(&mut app, "~/new");
        app.refresh_project_picker();
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Action::NewRemoteSession {
                machine: "studio".into(),
                term: "~/new".into(),
                exact: false,
            })
        );
    }

    /// An older taw's answer is kept for the run: the next `n` there says to update it at once (no settle, no
    /// picker) and still asks, without saying it twice; a later list from that machine (taw updated) gives the
    /// picker at the `n` after.
    /// Mutation: `far_answered` does not keep the mark (`far_old.insert` removed).
    #[test]
    fn an_old_taws_answer_is_kept_so_the_next_n_says_to_update_at_once() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        let said = Some(words::update_taw_to_make_sessions("studio"));
        {
            let _old = rig.fake_saying(OLD_TAW_CANDIDATES_STDERR, 2);
            let _ = press(&mut app, KeyCode::Char('n'));
            folders_answered(&mut feed, &mut app);
            assert!(!app.overlay.is_open(), "the first answer closes the picker");
            assert_eq!(toast_of(&app), said);
            app.toast = None;
            let _ = press(&mut app, KeyCode::Char('n'));
            assert!(!app.overlay.is_open(), "the second n opens nothing");
            assert_eq!(toast_of(&app), said, "the second n says it at once");
            assert_eq!(app.far_ask.as_deref(), Some("studio"), "it still asks");
            app.toast = None;
            folders_answered(&mut feed, &mut app);
            assert!(!app.overlay.is_open(), "the answer opens nothing either");
            assert_eq!(toast_of(&app), None, "and does not say it twice");
        }
        let _new = rig.fake(FOLDERS, 0, false);
        let _ = press(&mut app, KeyCode::Char('n'));
        assert!(!app.overlay.is_open(), "still the mark at this n");
        folders_answered(&mut feed, &mut app);
        let _ = press(&mut app, KeyCode::Char('n'));
        assert_eq!(
            far_picker_of(&app).as_deref(),
            Some("studio"),
            "the taw was updated"
        );
    }

    fn far_list_of(name: &str, dir: &str) -> crate::tui::picker::FarList {
        crate::tui::picker::FarList {
            folders: vec![crate::tui::picker::FarFolder {
                kind: "zoxide".into(),
                name: name.into(),
                dir: dir.into(),
                session: None,
            }],
            truncated: false,
            sessions_error: None,
        }
    }

    /// Gives up on the lists in flight as if 100 s had passed, and waits until their threads are over.
    fn give_up_lists(feed: &mut Feed, app: &mut App) {
        feed.remote
            .settle_lists(app, Instant::now() + Duration::from_secs(100));
        let deadline = Instant::now() + Duration::from_secs(20);
        while feed.remote.listing("studio") {
            assert!(
                Instant::now() < deadline,
                "the ask's thread did not end in 20 s"
            );
            let _ = feed.remote.settle(app);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Another machine's answer never fills this machine's picker (it is kept for that machine's next n), and an
    /// answer that comes after Esc changes nothing on screen and is kept for the next n there.
    /// Mutation: `far_answered` fills any open picker (the `far.machine == machine` guard goes).
    #[test]
    fn an_answer_for_another_machine_or_after_esc_does_not_touch_the_picker() {
        let rig = Rig::new(None);
        let mut app = rig.app();
        select(&mut app, "studio:$4");
        let _ = press(&mut app, KeyCode::Char('n'));
        app.far_answered(
            "pi",
            FarAnswer::Folders(far_list_of("~/on-pi", "/home/pi/on-pi")),
        );
        assert_eq!(
            far_state(&app),
            ("studio".to_string(), Vec::new(), true, None),
            "studio's picker is as it was, still asking"
        );
        assert!(
            app.far_folders.contains_key("pi"),
            "pi's list is kept for pi"
        );
        let _ = press(&mut app, KeyCode::Esc);
        app.far_answered(
            "studio",
            FarAnswer::Folders(far_list_of("~/late", "/home/studio/late")),
        );
        assert!(matches!(app.overlay, Overlay::None), "nothing opens");
        let _ = press(&mut app, KeyCode::Char('n'));
        assert_eq!(far_state(&app).1, ["~/late"], "the next n shows it at once");
    }

    /// A second n while the ask is in flight makes no second ask.
    #[test]
    fn a_second_n_while_the_ask_is_in_flight_asks_nothing_more() {
        let rig = Rig::new(None);
        let _hang = rig.fake(FOLDERS, 0, true);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        let _ = press(&mut app, KeyCode::Char('n'));
        feed.ask_for_folders(&mut app);
        wait_for_sent(&rig, 3);
        let _ = press(&mut app, KeyCode::Esc);
        let _ = press(&mut app, KeyCode::Char('n'));
        feed.ask_for_folders(&mut app);
        assert!(
            feed.remote.listing("studio"),
            "the first ask is still on its way"
        );
        assert_eq!(rig.sent(), ["session", "candidates", "--json"], "one ask");
        give_up_lists(&mut feed, &mut app);
    }

    /// After an ask timed out, the next n asks again: the slot may still be held by the given-up thread, and the
    /// ask is put back until it is free, so the picker is filled and does not say asking for ever.
    /// Mutation: `ask_for_folders` does not put the ask back when the flight is given up.
    #[test]
    fn the_far_picker_asks_again_after_a_timed_out_ask() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        let hang = rig.fake(FOLDERS, 0, true);
        let _ = press(&mut app, KeyCode::Char('n'));
        feed.ask_for_folders(&mut app);
        wait_for_sent(&rig, 3);
        feed.remote
            .settle_lists(&mut app, Instant::now() + Duration::from_secs(100));
        let (_, _, asking, said) = far_state(&app);
        assert!(!asking);
        assert_eq!(
            said.as_deref(),
            Some(words::timed_out("studio", 20).as_str())
        );
        let _ = press(&mut app, KeyCode::Esc);
        drop(hang);
        let _answers = rig.fake(FOLDERS, 0, false);
        let _ = press(&mut app, KeyCode::Char('n'));
        let deadline = Instant::now() + Duration::from_secs(20);
        while far_state(&app).1.is_empty() {
            assert!(
                Instant::now() < deadline,
                "still asking after a timed-out ask: {:?}",
                far_state(&app)
            );
            feed.ask_for_folders(&mut app);
            let _ = feed.remote.settle(&mut app);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(far_state(&app).1.len(), 3);
    }

    fn wait_for_sent(rig: &Rig, lines: usize) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while rig.sent().len() < lines {
            assert!(Instant::now() < deadline, "the far command did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A local row still opens this Mac's picker, a machine that is away says why, and the popup says the row is
    /// read only.
    /// Mutation: the away and popup checks go (`!header.live || !self.is_app()` becomes false).
    #[test]
    fn n_on_a_local_row_opens_the_picker_and_elsewhere_it_refuses() {
        let rig = Rig::new(None);
        let mut app = rig.app();
        let local = app
            .rows
            .rows
            .iter()
            .position(|row| matches!(row, Row::Pane(p) if app.snap.panes[*p].machine.is_none()))
            .expect("a local pane");
        app.sel = local;
        let _ = press(&mut app, KeyCode::Char('n'));
        assert!(app.far_ask.is_none(), "nothing is asked of a machine");
        assert!(
            matches!(&app.overlay, Overlay::Project(p) if p.far.is_none()),
            "{:?}",
            toast_of(&app)
        );

        let mut away = app_over(&rig.cfg, five_and_two("idle", false));
        away.enter_app_mode(None, None);
        let pi = away
            .rows
            .rows
            .iter()
            .position(|row| matches!(row, Row::Session(s) if away.snap.spaces[*s].session_id.starts_with("pi:")))
            .expect("a session of pi, which is away");
        away.sel = pi;
        let _ = press(&mut away, KeyCode::Char('n'));
        assert!(matches!(away.overlay, Overlay::None));
        assert!(
            toast_of(&away).unwrap().starts_with("pi is not connected"),
            "{:?}",
            toast_of(&away)
        );

        let mut popup = app_over(&rig.cfg, five_and_two("idle", true));
        select(&mut popup, "studio:$4");
        let _ = press(&mut popup, KeyCode::Char('n'));
        assert!(
            matches!(popup.overlay, Overlay::None),
            "the popup opens no picker for it"
        );
        assert_eq!(toast_of(&popup), Some(words::read_only("studio")));
    }

    /// The far argv is exactly `open --json --no-switch -- <term>` (a dash term stays a term), a second press while
    /// it runs sends nothing, a success says made or already there with the folder, and when the list shows the
    /// session the row is selected and the route is Enter's.
    /// Mutation: `remote_argv` drops `--no-switch` or the `--`.
    #[test]
    fn a_session_made_on_the_machine_is_said_and_gone_in_to() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        let name = app
            .snap
            .spaces
            .iter()
            .find(|s| s.session_id == "studio:$4")
            .unwrap()
            .session_name
            .clone();
        let opened = OPENED.replace(r#""session":"garden""#, &format!(r#""session":"{name}""#));
        let guard = rig.fake(&opened, 0, false);
        // The cursor is on another session of studio, so the row the answer names is a move away.
        let other = app
            .snap
            .spaces
            .iter()
            .find(|s| s.session_id.starts_with("studio:") && s.session_id != "studio:$4")
            .expect("another session of studio")
            .session_id
            .clone();
        select(&mut app, &other);
        let before = app.sel;
        let action = Action::NewRemoteSession {
            machine: "studio".into(),
            term: "-odd".into(),
            exact: false,
        };
        send(&mut feed, &mut app, &action);
        send(&mut feed, &mut app, &action);
        assert_eq!(
            toast_of(&app).as_deref(),
            Some("studio is still answering the last action")
        );
        let routes = answered(&mut feed, &mut app);
        assert_eq!(
            rig.sent(),
            ["open", "--json", "--no-switch", "--", "-odd"],
            "sent once"
        );
        // Going in takes the toast down: it was about getting there, and is not there when the app is back.
        assert_eq!(toast_of(&app), None);
        assert_eq!(routes.len(), 1, "{routes:?}");
        assert!(
            matches!(&routes[0], Route::Attach { machine, target, .. } if machine == "studio" && target == "$4"),
            "{routes:?}"
        );
        assert_ne!(app.sel, before, "the cursor moved");
        assert!(
            matches!(app.current(), Some(Row::Session(s)) if app.snap.spaces[*s].session_id == "studio:$4")
        );
        drop(guard);
        // Already there says so, and with the cursor moved off before the answer nothing is gone in to: the toast
        // stays.
        let _again = rig.fake(&opened.replace("true", "false"), 0, false);
        send(&mut feed, &mut app, &action);
        move_off(&mut app);
        let _ = answered(&mut feed, &mut app);
        assert_eq!(
            toast_of(&app),
            Some(words::session_made(
                "studio",
                &name,
                "/home/studio/code/garden",
                false
            ))
        );
    }

    /// The app went into the session `n` made before the answer came (its row showed through a list read and Enter
    /// went in): the answer says nothing on the way back and goes in nowhere. An answer naming a session the app
    /// did not go into is said as before.
    /// Mutation: `settle` drops the `sent.entered.contains(&name)` arm.
    #[test]
    fn an_answer_about_the_session_the_app_went_into_says_nothing_on_the_way_back() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        let name = app
            .snap
            .spaces
            .iter()
            .find(|s| s.session_id == "studio:$4")
            .unwrap()
            .session_name
            .clone();
        let opened = OPENED.replace(r#""session":"garden""#, &format!(r#""session":"{name}""#));
        let action = Action::NewRemoteSession {
            machine: "studio".into(),
            term: "x".into(),
            exact: false,
        };
        // Another session gone into meanwhile, with the cursor off the row: the answer is said.
        let guard = rig.fake(&opened, 0, false);
        select(&mut app, "studio:$4");
        send(&mut feed, &mut app, &action);
        move_off(&mut app);
        feed.remote
            .went_into(&mut app, "studio", Some("somewhere-else"));
        let _ = answered(&mut feed, &mut app);
        assert_eq!(
            toast_of(&app),
            Some(words::session_made(
                "studio",
                &name,
                "/home/studio/code/garden",
                true
            ))
        );
        drop(guard);
        app.toast = None;
        // The session it names gone into meanwhile, with the cursor on its row (where the app would go in to
        // it): nothing is said and nothing is gone in to.
        let _again = rig.fake(&opened, 0, false);
        select(&mut app, "studio:$4");
        send(&mut feed, &mut app, &action);
        feed.remote.went_into(&mut app, "studio", Some(&name));
        let routes = answered(&mut feed, &mut app);
        assert_eq!(
            rig.sent(),
            ["open", "--json", "--no-switch", "--", "x"].repeat(2),
            "both sent"
        );
        assert_eq!(toast_of(&app), None);
        assert!(routes.is_empty(), "{routes:?}");
        assert!(feed.remote.awaiting.is_none());
    }

    /// A row that never shows leaves nothing selected after the wait and nothing hangs.
    /// Mutation: the wait never ends (`SESSION_WAIT` is not looked at).
    #[test]
    fn a_session_row_that_never_shows_selects_nothing_and_waits_for_nothing() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        let _fake = rig.fake(
            &OPENED.replace("garden\",\"created", "nowhere-listed\",\"created"),
            0,
            false,
        );
        select(&mut app, "studio:$4");
        let sel = app.sel;
        send(
            &mut feed,
            &mut app,
            &Action::NewRemoteSession {
                machine: "studio".into(),
                term: "garden".into(),
                exact: false,
            },
        );
        assert!(answered(&mut feed, &mut app).is_empty());
        assert!(
            feed.remote.awaiting.is_some(),
            "still waiting inside the wait"
        );
        feed.remote.awaiting.as_mut().unwrap().since =
            Instant::now() - SESSION_WAIT - Duration::from_secs(1);
        assert!(feed.remote.settle(&mut app).is_empty());
        assert!(feed.remote.awaiting.is_none(), "given up");
        assert_eq!(app.sel, sel, "nothing selected");
        assert!(
            toast_of(&app)
                .unwrap()
                .starts_with("made session nowhere-listed on studio")
        );
    }

    /// What a taw built before `open --no-switch` wrote for `taw open --json --no-switch -- x`: its stderr and
    /// exit status 2, copied from a run of master's release build (its `open --help` has no `--no-switch`) under
    /// `env -i` with a scratch HOME and TMUX_TMPDIR; nothing on stdout.
    const OLD_TAW_STDERR: &str = "error: unexpected argument '--no-switch' found\n\n  tip: to pass '--no-switch' as a value, use '-- --no-switch'\n\nUsage: taw open --json [TERMS]...\n\nFor more information, try '--help'.\n";

    /// A far error is toasted in the far words, an old taw's own clap error says to update it.
    /// Mutation: `Reply::OldTaw` reads as the generic refusal.
    #[test]
    fn a_far_error_is_toasted_and_an_old_taw_is_told_to_update() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        let action = Action::NewRemoteSession {
            machine: "studio".into(),
            term: "nothing-like-it".into(),
            exact: false,
        };
        let guard = rig.fake(NO_DIR, 1, false);
        send(&mut feed, &mut app, &action);
        assert!(answered(&mut feed, &mut app).is_empty());
        assert_eq!(
            toast_of(&app).as_deref(),
            Some("studio: no directory matches nothing-like-it")
        );
        drop(guard);
        let _old = rig.fake_saying(OLD_TAW_STDERR, 2);
        send(&mut feed, &mut app, &action);
        assert!(answered(&mut feed, &mut app).is_empty());
        assert_eq!(
            toast_of(&app),
            Some("update taw on studio to make sessions there from here".to_string())
        );
    }

    /// Status 2 with no envelope is the update words only when the stderr is a taw's clap refusing `--no-switch`
    /// or `open`: a wrapper script's message, a shell's syntax error and no stderr at all are said as what they
    /// are. Mutation: `clap_refused_open` always true.
    #[test]
    fn status_2_with_another_stderr_is_not_the_update_words() {
        for (stderr, said) in [
            (
                "wrapper: the taw there is being upgraded, try again\n",
                "studio: it ended with status 2 and said: wrapper: the taw there is being upgraded, try again",
            ),
            (
                "sh: -c: line 1: syntax error near unexpected token `)'\nsh: -c: line 1: `taw open )'\n",
                "studio: it ended with status 2 and said: sh: -c: line 1: syntax error near unexpected token `)'",
            ),
            (
                "",
                "studio: it ended with status 2 and no answer taw can read",
            ),
        ] {
            let rig = Rig::new(None);
            let (mut feed, mut app) = (rig.feed(), rig.app());
            select(&mut app, "studio:$4");
            let _far = rig.fake_saying(stderr, 2);
            send(
                &mut feed,
                &mut app,
                &Action::NewRemoteSession {
                    machine: "studio".into(),
                    term: "api".into(),
                    exact: false,
                },
            );
            assert!(answered(&mut feed, &mut app).is_empty());
            assert_eq!(toast_of(&app).as_deref(), Some(said), "{stderr:?}");
        }
    }

    /// Makes studio list a session named `name`, as its feed does a settle after the answer: the space is in the
    /// snapshot, and its row in the list unless `shown` is false (a row the filter hides).
    fn list_session(app: &mut App, name: &str, shown: bool) {
        let mut space = app
            .snap
            .spaces
            .iter()
            .find(|s| s.session_id == "studio:$4")
            .unwrap()
            .clone();
        space.session_id = format!("studio:${}", 100 + app.snap.spaces.len());
        space.session_name = name.to_string();
        app.snap.spaces.push(space);
        if shown {
            let at = app.snap.spaces.len() - 1;
            app.rows.rows.push(Row::Session(at));
        }
    }

    /// Moves the cursor to a row of this machine's own.
    fn move_off(app: &mut App) {
        app.sel = app
            .rows
            .rows
            .iter()
            .position(|row| matches!(row, Row::Pane(p) if app.snap.panes[*p].machine.is_none()))
            .expect("a local pane");
    }

    /// `n` is answered on the row the cursor is on, with a session named `name` that the list does not show
    /// yet: the app is waiting for its row. The guard keeps the stand-in ssh.
    fn made_not_yet_shown(rig: &Rig, feed: &mut Feed, app: &mut App, name: &str) -> seam::Guard {
        let guard = rig.fake(
            &OPENED.replace("garden\",\"created", &format!("{name}\",\"created")),
            0,
            false,
        );
        send(
            feed,
            app,
            &Action::NewRemoteSession {
                machine: "studio".into(),
                term: "x".into(),
                exact: false,
            },
        );
        assert!(answered(feed, app).is_empty());
        assert!(feed.remote.awaiting.is_some(), "waiting for its row");
        guard
    }

    /// The cursor moved to another row before the list showed the new one: nothing is selected or gone in to,
    /// and the wait is over.
    /// Mutation: `go_in_to_awaited` stops comparing `waiting.at` with the cursor's row.
    #[test]
    fn the_app_does_not_go_in_once_the_cursor_has_left_the_row() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        let _fake = made_not_yet_shown(&rig, &mut feed, &mut app, "newbie");
        move_off(&mut app);
        let sel = app.sel;
        list_session(&mut app, "newbie", true);
        assert!(feed.remote.settle(&mut app).is_empty());
        assert!(feed.remote.awaiting.is_none(), "the wait is over");
        assert_eq!(app.sel, sel, "nothing was selected");
    }

    /// The row shows after the wait ran out: no route, even though it is listed and the cursor never moved.
    /// Mutation: the `SESSION_WAIT` test is taken out of the first check of `go_in_to_awaited`.
    #[test]
    fn the_app_does_not_go_in_to_a_row_that_shows_after_the_wait() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        let _fake = made_not_yet_shown(&rig, &mut feed, &mut app, "newbie");
        let sel = app.sel;
        list_session(&mut app, "newbie", true);
        feed.remote.awaiting.as_mut().unwrap().since =
            Instant::now() - SESSION_WAIT - Duration::from_secs(1);
        assert!(feed.remote.settle(&mut app).is_empty());
        assert!(feed.remote.awaiting.is_none(), "the wait is over");
        assert_eq!(app.sel, sel, "nothing was selected");
    }

    /// A question is open when the row shows: the app does not take the screen from it.
    /// Mutation: `go_in_to_awaited` stops looking at `app.overlay.is_open()`.
    #[test]
    fn the_app_does_not_go_in_over_an_open_question() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        let _fake = made_not_yet_shown(&rig, &mut feed, &mut app, "newbie");
        let sel = app.sel;
        let _ = press(&mut app, KeyCode::Char('x'));
        assert!(question(&app).contains("studio"), "the question is open");
        list_session(&mut app, "newbie", true);
        assert!(feed.remote.settle(&mut app).is_empty());
        assert!(feed.remote.awaiting.is_none(), "the wait is over");
        assert!(app.overlay.is_open(), "the question stays");
        assert_eq!(app.sel, sel, "nothing was selected");
    }

    /// A filter hides the new row: no route, and the cursor stays where it was.
    /// Mutation: `go_in_to_awaited` goes in when the row is not in `app.rows` (`shown?` becomes a lookup that
    /// falls back to the old `sel`).
    #[test]
    fn the_app_does_not_go_in_to_a_row_the_filter_hides() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        let name = app.session_name_of("studio:$4");
        select(&mut app, "studio:$4");
        let _fake = made_not_yet_shown(&rig, &mut feed, &mut app, "newbie");
        app.filter = Some(crate::tui::input::Input::new(&name));
        app.rebuild();
        select(&mut app, "studio:$4");
        let sel = app.sel;
        list_session(&mut app, "newbie", false);
        assert!(feed.remote.settle(&mut app).is_empty());
        assert!(feed.remote.awaiting.is_none(), "the wait is over");
        assert_eq!(app.sel, sel, "sel is as it was");
    }

    /// `n` on a machine's empty-machine row, then the cursor moves to another row that has no id: that is a
    /// different row, and nothing is gone in to.
    /// Mutation: `row_identity` answers `None` for the rows with no id.
    #[test]
    fn a_row_with_no_id_is_not_the_same_row_as_another_with_none() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        app.rows.rows.push(Row::NoSession(0));
        let from = app.rows.rows.len() - 1;
        app.rows.rows.push(Row::NoSession(1));
        let to = app.rows.rows.len() - 1;
        app.sel = from;
        let _fake = made_not_yet_shown(&rig, &mut feed, &mut app, "newbie");
        app.sel = to;
        list_session(&mut app, "newbie", true);
        assert!(feed.remote.settle(&mut app).is_empty());
        assert!(feed.remote.awaiting.is_none(), "the wait is over");
        assert_eq!(app.sel, to, "nothing was selected");
    }

    /// `n` on a machine's empty-machine row: the new session's row replaces it on the same machine, and the
    /// cursor, which stays at that index, is on the awaited row. That is where it was: the app goes in.
    /// Mutation: `go_in_to_awaited` stops counting the awaited session's row as the empty row's place.
    #[test]
    fn the_app_goes_in_when_the_new_row_replaces_the_empty_machine_row_under_the_cursor() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        let studio = app
            .snap
            .machines
            .iter()
            .position(|header| header.name == "studio")
            .expect("studio's header");
        app.rows.rows.push(Row::NoSession(studio));
        let at = app.rows.rows.len() - 1;
        app.sel = at;
        assert_eq!(app.row_identity().as_deref(), Some("empty row of studio"));
        let _fake = made_not_yet_shown(&rig, &mut feed, &mut app, "newbie");
        list_session(&mut app, "newbie", false);
        let newest = app.snap.spaces.len() - 1;
        app.rows.rows[at] = Row::Session(newest);
        let routes = feed.remote.settle(&mut app);
        assert_eq!(routes.len(), 1, "{routes:?}");
        assert!(
            matches!(&routes[0], Route::Attach { machine, .. } if machine == "studio"),
            "{routes:?}"
        );
        assert_eq!(app.sel, at, "the cursor is on the new row");
        assert!(feed.remote.awaiting.is_none());
    }

    /// `n` on a machine's empty-machine row, and the far feed's snapshot with the new session reaches the list
    /// before the reply to `open` is taken: the new row has replaced the empty one under the cursor already, so
    /// the row the cursor is on is not the row `n` was pressed on, and still the app goes in.
    /// Mutation: the answer's `here` compares only `sent.row` with the cursor's row (no empty-row rule).
    #[test]
    fn the_app_goes_in_when_the_list_shows_the_new_row_before_the_answer_is_taken() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        let studio = app
            .snap
            .machines
            .iter()
            .position(|header| header.name == "studio")
            .expect("studio's header");
        app.rows.rows.push(Row::NoSession(studio));
        let at = app.rows.rows.len() - 1;
        app.sel = at;
        assert_eq!(app.row_identity().as_deref(), Some("empty row of studio"));
        let _fake = rig.fake(
            &OPENED.replace("garden\",\"created", "newbie\",\"created"),
            0,
            false,
        );
        send(
            &mut feed,
            &mut app,
            &Action::NewRemoteSession {
                machine: "studio".into(),
                term: "x".into(),
                exact: false,
            },
        );
        // Before any settle: the feed's snapshot is in, its row has replaced the empty one.
        list_session(&mut app, "newbie", false);
        let newest = app.snap.spaces.len() - 1;
        app.rows.rows[at] = Row::Session(newest);
        let routes = answered(&mut feed, &mut app);
        assert_eq!(routes.len(), 1, "{routes:?}; toast {:?}", toast_of(&app));
        assert!(
            matches!(&routes[0], Route::Attach { machine, .. } if machine == "studio"),
            "{routes:?}"
        );
        assert_eq!(app.sel, at, "the cursor is on the new row");
        assert!(feed.remote.awaiting.is_none());
    }

    /// The happy path: the cursor stays on the row `n` was pressed on, the list shows the new row one settle
    /// later, and the app selects it and goes in as Enter on it does.
    #[test]
    fn the_app_goes_in_to_the_new_row_when_it_shows_with_the_cursor_where_n_was_pressed() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        let _fake = made_not_yet_shown(&rig, &mut feed, &mut app, "newbie");
        let before = app.sel;
        list_session(&mut app, "newbie", true);
        let routes = feed.remote.settle(&mut app);
        let newest = app.snap.spaces.last().unwrap().session_id.clone();
        assert_eq!(routes.len(), 1, "{routes:?}");
        assert!(
            matches!(&routes[0], Route::Attach { machine, target, .. } if machine == "studio" && target == newest.strip_prefix("studio:").unwrap()),
            "{routes:?}"
        );
        assert_ne!(app.sel, before, "the cursor moved to the new row");
        assert!(
            matches!(app.current(), Some(Row::Session(s)) if app.snap.spaces[*s].session_id == newest)
        );
        assert!(feed.remote.awaiting.is_none());
    }

    /// There is one wait for a made session, and the newest `n` owns it: `n` on studio, then on pi, both answered,
    /// goes in to pi's session only, and studio's wait is gone.
    /// Mutation: a wait is set only when there is none (`self.awaiting.is_none()` guards the assignment).
    #[test]
    fn the_newest_ns_wait_replaces_an_older_one() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        feed.machines.push(Machine {
            name: "pi".into(),
            ssh: "pi".into(),
            taw: None,
        });
        let _fake = made_not_yet_shown(&rig, &mut feed, &mut app, "newbie");
        let pi = app
            .snap
            .spaces
            .iter()
            .find(|s| s.session_id.starts_with("pi:"))
            .expect("a session of pi");
        let (pi_id, pi_name) = (pi.session_id.clone(), pi.session_name.clone());
        select(&mut app, &pi_id);
        fs::write(
            rig.path("envelope.txt"),
            format!(
                "{}\n",
                OPENED.replace("garden\",\"created", &format!("{pi_name}\",\"created"))
            ),
        )
        .unwrap();
        send(
            &mut feed,
            &mut app,
            &Action::NewRemoteSession {
                machine: "pi".into(),
                term: "y".into(),
                exact: false,
            },
        );
        let routes = answered_by(&mut feed, &mut app, "pi");
        assert_eq!(routes.len(), 1, "{routes:?}");
        assert!(
            matches!(&routes[0], Route::Attach { machine, target, .. } if machine == "pi" && Some(target.as_str()) == pi_id.strip_prefix("pi:")),
            "{routes:?}"
        );
        assert!(feed.remote.awaiting.is_none(), "studio's wait is gone");
        // The row studio made shows now: nothing goes in to it.
        list_session(&mut app, "newbie", true);
        assert!(feed.remote.settle(&mut app).is_empty());
    }

    /// A second `n` on the same row, answered before the first one's row showed, takes over the one wait: when
    /// both rows show, the app goes in to the second only.
    /// Mutation: a wait is set only when there is none (`self.awaiting.is_none()` guards the assignment).
    #[test]
    fn a_second_n_on_the_same_row_replaces_the_first_ones_wait() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        let _fake = made_not_yet_shown(&rig, &mut feed, &mut app, "first");
        fs::write(
            rig.path("envelope.txt"),
            format!(
                "{}\n",
                OPENED.replace("garden\",\"created", "second\",\"created")
            ),
        )
        .unwrap();
        send(
            &mut feed,
            &mut app,
            &Action::NewRemoteSession {
                machine: "studio".into(),
                term: "y".into(),
                exact: false,
            },
        );
        assert!(answered(&mut feed, &mut app).is_empty());
        list_session(&mut app, "first", true);
        list_session(&mut app, "second", true);
        let second = app.snap.spaces.last().unwrap().session_id.clone();
        let routes = feed.remote.settle(&mut app);
        assert_eq!(routes.len(), 1, "{routes:?}");
        assert!(
            matches!(&routes[0], Route::Attach { target, .. } if Some(target.as_str()) == second.strip_prefix("studio:")),
            "{routes:?}"
        );
    }

    /// A folder that is nowhere, from a far taw that said nothing more, names the term; and the same answer under
    /// a token that is not the one sent still never says the row is gone.
    /// Mutation: the `Reply::Gone` arm of `NewRemoteSession` needs `current` again (a stale token reads "gone").
    #[test]
    fn a_far_folder_that_is_nowhere_keeps_its_own_words_even_when_the_token_is_stale() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        let action = Action::NewRemoteSession {
            machine: "studio".into(),
            term: "nothing-like-it".into(),
            exact: false,
        };
        let silent = r#"{"id":"cli:open","error":{"code":"not_found","message":""}}"#;
        let words = "studio: no directory matches nothing-like-it";
        for (said, stale) in [(silent, false), (silent, true), (NO_DIR, true)] {
            let _fake = rig.fake(said, 1, false);
            send(&mut feed, &mut app, &action);
            if stale {
                feed.remote.pending.get_mut("studio").unwrap().token += 7;
            }
            assert!(answered(&mut feed, &mut app).is_empty());
            assert_eq!(toast_of(&app).as_deref(), Some(words), "{said} {stale}");
        }
    }

    /// The far folder named in the toast of an empty `not_found` is cleaned like the rest of the far words: a mark
    /// that reorders text, in a folder name the far list gave, never reaches the toast.
    /// Mutation: `words::no_folder` is given the folder as it came (`plain` removed at the call).
    #[test]
    fn the_far_folder_in_the_not_found_toast_is_cleaned() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        let _fake = rig.fake(
            r#"{"id":"cli:open","error":{"code":"not_found","message":""}}"#,
            1,
            false,
        );
        send(
            &mut feed,
            &mut app,
            &Action::NewRemoteSession {
                machine: "studio".into(),
                term: "/home/studio/gone\u{202e}txt.exe".into(),
                exact: false,
            },
        );
        assert!(answered(&mut feed, &mut app).is_empty());
        assert_eq!(
            toast_of(&app).as_deref(),
            Some("studio: no directory matches /home/studio/gonetxt.exe")
        );
    }

    /// A far error that carries no message is a sentence, not `studio: `.
    /// Mutation: `words::refused` formats an empty message as it did.
    #[test]
    fn a_far_error_with_no_message_is_a_sentence() {
        let rig = Rig::new(None);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        select(&mut app, "studio:$4");
        let _fake = rig.fake(
            r#"{"id":"cli:open","error":{"code":"internal","message":""}}"#,
            1,
            false,
        );
        send(
            &mut feed,
            &mut app,
            &Action::NewRemoteSession {
                machine: "studio".into(),
                term: "x".into(),
                exact: false,
            },
        );
        assert!(answered(&mut feed, &mut app).is_empty());
        assert_eq!(
            toast_of(&app).as_deref(),
            Some("studio answered with an error and no message")
        );
    }

    /// The machine whose picker is open, when one is.
    fn far_picker_of(app: &App) -> Option<String> {
        match &app.overlay {
            Overlay::Project(picker) => picker.far.as_ref().map(|far| far.machine.clone()),
            _ => None,
        }
    }

    /// The row of a session of this machine's own, found among the rows as they are built.
    fn local_session_row(app: &App) -> usize {
        app.rows
            .rows
            .iter()
            .position(|row| matches!(row, Row::Session(s) if app.snap.spaces[*s].machine.is_none()))
            .expect("a session row of this machine")
    }

    /// In the flat list `n` aims at the machine of the selected row: studio's pane asks for studio, this
    /// machine's pane opens the picker.
    /// Mutation: `new_session` looks at `machine_at` of the cursor instead of `machine_of_row` (no machine for
    /// a flat row, so the picker opens).
    #[test]
    fn n_in_the_flat_list_aims_at_the_selected_rows_machine() {
        let rig = Rig::new(None);
        let mut app = rig.app();
        let _ = press(&mut app, KeyCode::Char('f'));
        assert!(
            !app.rows
                .rows
                .iter()
                .any(|row| matches!(row, Row::Machine(_))),
            "the flat list has no headers"
        );
        select(&mut app, "studio:%8");
        let _ = press(&mut app, KeyCode::Char('n'));
        assert_eq!(
            far_picker_of(&app).as_deref(),
            Some("studio"),
            "{:?}",
            toast_of(&app)
        );
        let _ = press(&mut app, KeyCode::Esc);
        app.sel = app
            .rows
            .rows
            .iter()
            .position(|row| matches!(row, Row::Pane(p) if app.snap.panes[*p].machine.is_none()))
            .expect("a pane of this machine");
        let _ = press(&mut app, KeyCode::Char('n'));
        assert!(
            matches!(&app.overlay, Overlay::Project(p) if p.far.is_none()),
            "{:?}",
            toast_of(&app)
        );
    }

    /// Under a filter the rows are the ones that match, and `n` aims at the machine of the selected one.
    /// Mutation: as the flat list's.
    #[test]
    fn n_under_a_filter_aims_at_the_selected_rows_machine() {
        let rig = Rig::new(None);
        let mut app = rig.app();
        app.filter = Some(crate::tui::input::Input::new("photos"));
        app.rebuild();
        select(&mut app, "studio:%8");
        let _ = press(&mut app, KeyCode::Char('n'));
        assert_eq!(
            far_picker_of(&app).as_deref(),
            Some("studio"),
            "{:?}",
            toast_of(&app)
        );
        let _ = press(&mut app, KeyCode::Esc);
        let local = app
            .snap
            .spaces
            .iter()
            .find(|s| s.machine.is_none())
            .expect("a session of this machine")
            .session_name
            .clone();
        app.filter = Some(crate::tui::input::Input::new(&local));
        app.rebuild();
        app.sel = local_session_row(&app);
        let _ = press(&mut app, KeyCode::Char('n'));
        assert!(
            matches!(&app.overlay, Overlay::Project(p) if p.far.is_none()),
            "{:?}",
            toast_of(&app)
        );
    }

    /// The header line of a machine, as the real row building makes it, aims at that machine: studio asks for a
    /// folder, pi (away) says why it cannot.
    /// Mutation: `machine_of_row` loses its `Row::Machine(Some(at))` arm.
    #[test]
    fn n_on_a_machines_header_line_from_the_real_rows_aims_at_that_machine() {
        let rig = Rig::new(None);
        let header_of = |app: &App, name: &str| {
            app.rows
                .rows
                .iter()
                .position(|row| matches!(row, Row::Machine(Some(at)) if app.snap.machines[*at].name == name))
                .unwrap_or_else(|| panic!("no header line for {name}"))
        };
        let mut app = rig.app();
        app.sel = header_of(&app, "studio");
        let _ = press(&mut app, KeyCode::Char('n'));
        assert_eq!(
            far_picker_of(&app).as_deref(),
            Some("studio"),
            "{:?}",
            toast_of(&app)
        );
        let mut away = app_over(&rig.cfg, five_and_two("idle", false));
        away.enter_app_mode(None, None);
        away.sel = header_of(&away, "pi");
        let _ = press(&mut away, KeyCode::Char('n'));
        assert!(matches!(away.overlay, Overlay::None));
        assert!(
            toast_of(&away).unwrap().starts_with("pi is not connected"),
            "{:?}",
            toast_of(&away)
        );
    }

    /// This Mac's `pre_close` is asked for this Mac's row and never for a machine's.
    /// Mutation: `Feed::perform` stops sending a machine's action to `perform_remote`.
    #[test]
    fn this_macs_hooks_are_never_asked_about_a_remote_row() {
        let dir = std::env::temp_dir().join(format!("taw-hook-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let hook = dir.join("hook.txt");
        let _ = fs::remove_file(&hook);
        let rig = Rig::new(Some(&format!("echo asked >> '{}'", hook.display())));
        let _fake = rig.fake(CLOSED, 0, false);
        let (mut feed, mut app) = (rig.feed(), rig.app());
        let taw = Path::new("/nonexistent/taw");
        let own = Action::KillPane { pane: "%3".into() };
        crate::tui::actions::exec(&rig.tmux, &rig.cfg, &rig.paths, taw, &own, None).unwrap();
        let asked = fs::read_to_string(&hook)
            .unwrap_or_default()
            .lines()
            .count();
        assert!(asked > 0, "the recorder works for this Mac's own row");
        send(
            &mut feed,
            &mut app,
            &Action::KillPane {
                pane: "studio:%8".into(),
            },
        );
        answered(&mut feed, &mut app);
        assert_eq!(rig.sent(), ["pane", "close", "%8"]);
        let after = fs::read_to_string(&hook)
            .unwrap_or_default()
            .lines()
            .count();
        assert_eq!(after, asked, "a remote row asked this Mac's hook");
        let _ = fs::remove_dir_all(&dir);
    }

    /// `unprefixed` takes the machine's name off every id of an action and leaves this Mac's actions alone.
    #[test]
    fn unprefixed_names_the_machine_and_strips_its_ids() {
        let stripped = unprefixed(&Action::RenameWindow {
            window: "studio:@5".into(),
            name: "x".into(),
        });
        assert_eq!(
            stripped,
            Some((
                "studio".to_string(),
                Action::RenameWindow {
                    window: "@5".into(),
                    name: "x".into()
                }
            ))
        );
        assert_eq!(unprefixed(&Action::KillPane { pane: "%8".into() }), None);
        assert_eq!(
            unprefixed(&Action::SwitchWorkspace {
                session: "studio:$4".into()
            }),
            None
        );
    }
}

//! The app child's screen: [`run_app`], beside [`super::run`].
//!
//! The app is the whole terminal and has no tmux client of its own, so nothing here names a client:
//! the list is this Mac's sessions and the machines', merged. A landing (Enter on a row) leaves the
//! screen, runs `tmux attach` as a child with the terminal and waits for it ([`Feed::go_in`]): the
//! app is what the terminal comes back to. Everything the popup's loop does for a client (the bar,
//! the prefix chord, `--from`) is left out, and the top line ([`super::view`]) is the app's own.

mod machine;
mod remote_actions;
mod remote_preview;
mod toasts;

pub use machine::GoTarget;

use std::os::fd::RawFd;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyEventKind};

use super::app::{App, AppEnd, walk};
use super::{
    GIT_TTL, LENT, Lending, Screen, TICK, actions, capture_preview, data, follow_preview,
    lend_through, machines, overlays, theme, tree, view, zoxide_dirs,
};
use crate::config::Config;
use crate::machine::config::{ConfigWatch, load_machines, stamp_of};
use crate::machine::conn::{self, ConnCtx, Timing};
use crate::machine::files::{self, AppRecord};
use crate::machine::machines::Machines;
use crate::machine::ssh::Ssh;
use crate::machine::wire::{Down, Left};
use crate::machine::{Machine, MachineView, feed};
use crate::paths::Paths;
use crate::session::worktree::WorktreeRecord;
use crate::tmux::{SessionInfo, Tmux};
use data::Snapshot;

/// Set by the handler of `SIGTERM` and `SIGHUP` to the signal that came: the supervisor passed one on, or the
/// terminal went. 0 while none did.
static SIGNALLED: AtomicI32 = AtomicI32::new(0);

extern "C" fn note_signal(signal: libc::c_int) {
    SIGNALLED.store(signal, Ordering::SeqCst);
}

/// Whether the app was asked to end by a signal (`SIGTERM` or `SIGHUP`). The screen's loop looks at it
/// after each wait and leaves, so the terminal is put away; whatever else waits on this process reads it
/// too.
pub(crate) fn signalled() -> bool {
    SIGNALLED.load(Ordering::SeqCst) != 0
}

/// The signal the app was asked to end by, or 0 while it was not.
fn the_signal() -> libc::c_int {
    SIGNALLED.load(Ordering::SeqCst)
}

/// From here a `SIGTERM` or `SIGHUP` only sets [`signalled`], so it never kills the app with the
/// terminal still raw, on the alternate screen and with the mouse captured.
fn catch_signals() {
    // Ignored by a parent, SIGCHLD is ignored here too, and the wait for an attach client would fail with ECHILD.
    crate::cli::app::reset_sigchld();
    // SAFETY: `signal` with a handler that only stores to an atomic.
    unsafe {
        for signal in [libc::SIGTERM, libc::SIGHUP] {
            libc::signal(
                signal,
                note_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
            );
        }
    }
}

/// How often the watchdog looks, and how long it gives the screen's loop to end by itself.
const WATCH: Duration = Duration::from_millis(200);
const GRACE: Duration = Duration::from_secs(2);

/// How long the app waits for a client it has told to end.
const CLIENT_END_WAIT: Duration = Duration::from_millis(600);

/// How long the app waits for an ssh it has killed (`SIGKILL`): the kill cannot be refused, so this is for a
/// process that is slow to be reaped, and the wait must not hold the app up.
const KILLED_REAP_WAIT: Duration = Duration::from_millis(200);

/// The whole of the main thread's own ending of an ssh that ignores `SIGHUP`, from a signal to the restore bytes (a
/// look of [`WAIT_LOOK`], the wait, the `SIGKILL` and its reap), with a margin for the poll of the machines and for
/// sleeps that run long under load, fits in [`GRACE`]: the watchdog, which starts counting at the same signal, never
/// ends the process before the app has killed the ssh and written the restore bytes.
const _: () = assert!(
    WAIT_LOOK.as_millis() + CLIENT_END_WAIT.as_millis() + KILLED_REAP_WAIT.as_millis() + 500
        <= GRACE.as_millis()
);

/// What the watchdog makes of how things are.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Watch {
    Fine,
    /// The terminal is gone: nothing is left to put away.
    EndNow,
    /// The supervisor is gone or a signal was passed on: the loop is given [`GRACE`] to put a live terminal
    /// away, then the process ends.
    EndSoon,
}

/// Whether a process that started under `started_under` and is now under `now_under` has lost its parent: a
/// different one took it over, or it is `init`'s (1). The second is for a supervisor that died before this
/// process first looked, which leaves `started_under` at 1 too. A supervisor that is itself pid 1 (`taw app` as a
/// container's entrypoint) has every child judged orphaned at its first look, so the app ends at once: that is not
/// a supported way to run it, which needs a terminal and a tmux of its own.
fn gone_from(started_under: libc::pid_t, now_under: libc::pid_t) -> bool {
    now_under != started_under || now_under == 1
}

/// The watchdog's decision: `started_under` and `now_under` are the parent's pid at the start and now.
fn judge(
    started_under: libc::pid_t,
    now_under: libc::pid_t,
    terminal: bool,
    signalled: bool,
) -> Watch {
    if !terminal {
        Watch::EndNow
    } else if gone_from(started_under, now_under) || signalled {
        Watch::EndSoon
    } else {
        Watch::Fine
    }
}

/// Whether the watchdog writes the screen's restore bytes at its end: only when the terminal is still there and
/// the screen is not lent. While a program (a tmux client now) has the terminal the screen was put away already
/// and a second leave of the alternate screen would restore the cursor the first one saved, over what that
/// program wrote since; the main thread, which polls every [`WAIT_LOOK`] while it waits for the program, ends it.
fn puts_away(lent: bool, terminal: bool) -> bool {
    !lent && terminal
}

/// Whether the terminal on `fd` is still there. Two ways it is not, each by its own probe: a revoked one
/// (tmux hung the pane up) is no terminal to `isatty`, though reads of it come back at once with nothing;
/// and one whose master closed with no revoke (the emulator's end went) is still a terminal to `isatty` on
/// macOS (Linux hangs the slave up, so `isatty` says no there) but polls as hung up, which a live one never
/// does, input waiting or not (tried on macOS: a closed master gives `POLLHUP`, an open one never). What no
/// probe tells is a terminal that is there and is not read by anyone (a stopped emulator): that one is not
/// gone, and stays the signals' business.
pub fn terminal_is_there(fd: libc::c_int) -> bool {
    // SAFETY: `isatty` takes a descriptor number and touches no memory.
    if unsafe { libc::isatty(fd) } != 1 {
        return false;
    }
    let mut look = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `poll` of one `pollfd` that is alive, with no wait; an error leaves `revents` at 0.
    unsafe { libc::poll(&mut look, 1, 0) };
    look.revents & libc::POLLHUP == 0
}

/// Puts the terminal on standard output away without the loop's help: one `write(2)` of `away`
/// ([`super::restore_sequence`]), and the `found` modes set if raw mode is on ([`super::leave_raw`]). Nothing here
/// waits for a lock of the screen's.
fn put_the_terminal_away(away: &[u8], found: Option<&libc::termios>) {
    // SAFETY: `write` of a buffer that is alive, to descriptor 1; a short or failed write is all there is.
    unsafe {
        libc::write(1, away.as_ptr().cast(), away.len());
    }
    super::leave_raw(found);
}

/// A thread that ends this process when the screen's loop cannot be relied on to: crossterm's wait for a
/// key does not come back to the loop on a revoked terminal (it reads nothing for ever), so a flag the loop
/// looks at is never looked at. Looks every [`WATCH`]; see [`judge`].
fn start_watchdog(paths: &Paths) {
    // SAFETY: `getppid` takes nothing and cannot fail.
    let started_under = unsafe { libc::getppid() };
    let paths = paths.clone();
    let pid = std::process::id();
    // Made here, so that the thread allocates nothing and takes no lock of the main loop's when it ends.
    let away = super::restore_sequence();
    // A copy of the modes found before any raw mode, taken here so that the thread reads and locks nothing of the
    // screen's ([`super::note_found_modes`] reads the terminal now, the first time only).
    let found = super::note_found_modes();
    let _ = std::thread::Builder::new()
        .name("app-watchdog".into())
        .spawn(move || {
            let mut asked = None;
            loop {
                std::thread::sleep(WATCH);
                // SAFETY: as above.
                let now_under = unsafe { libc::getppid() };
                let end = match judge(started_under, now_under, terminal_is_there(0), signalled()) {
                    Watch::Fine => false,
                    Watch::EndNow => true,
                    Watch::EndSoon => asked.get_or_insert_with(Instant::now).elapsed() >= GRACE,
                };
                if end {
                    // The record goes first, so that file IO does not run between the terminal being put away
                    // and the end: a main loop that came out of a slow tick then would draw onto the main screen.
                    if gone_from(started_under, now_under) {
                        // Nothing else will take the record of an app whose supervisor is gone.
                        files::remove_app_record(&paths, pid);
                    }
                    // The loop was too slow to look (a tick forks several tmux calls) or is stuck. A live
                    // terminal is put away here, as the loop would, so the shell is not left a raw, alternate
                    // screen with the mouse captured. While a client has the terminal the main thread is in
                    // `Feed::wait_for`, polls every 150 ms and ends the client itself, an ssh that ignores the
                    // hangup included (killed, then the restore bytes): that sequence fits in `GRACE` (see the
                    // assert at its constants), so a main thread that is merely in it is covered. A watchdog that
                    // fires meanwhile only ends the process: it never writes over a lent screen and never reaps.
                    // Only a main thread that is stuck outside `wait_for`'s look (in `hub.poll`, in the record's
                    // file write or in `spawn`) for the whole of `GRACE` is left: its client is left running, and
                    // ends when its terminal is hung up or it is detached.
                    if puts_away(LENT.load(Ordering::SeqCst), terminal_is_there(1)) {
                        put_the_terminal_away(&away, found.as_ref());
                    }
                    // `_exit` skips `Machines`' drop: the connection children are not ended by their pids, they
                    // end on EOF of their piped stdin when this process is gone, and the keeper's lease is not
                    // given up, so the followers wait for it to run out (15 s) before one takes over.
                    // SAFETY: `_exit` ends the process at once without running anything of ours.
                    unsafe { libc::_exit(1) };
                }
            }
        });
}

/// Whether the app must end now: a signal was passed on, or the supervisor that started it is gone (killed by
/// its pid), so the terminal is back at the shell, and this app would draw on it and read its keys beside it.
/// The end puts the screen away (a lent screen is away already, and stays so) and takes the record; the
/// watchdog's look at the same thing is for a loop that is stuck.
fn must_end(feed: &Feed) -> bool {
    #[cfg(test)]
    if end_by_seam() {
        return true;
    }
    signalled() || feed.record.orphaned()
}

#[cfg(test)]
thread_local! {
    /// The checks of [`must_end`] this test's thread still lets pass before it answers true (and goes on
    /// answering true), set by [`end_after_checks`]: the signal flag and the supervisor are the whole process's,
    /// so a test cannot make an app end in the middle of a wait any other way.
    static END_AFTER: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// From now on this test's thread answers [`must_end`] true at its `n`th check (1 is the next one) and after it.
/// `None` puts the product's own answer back. Not in the product build.
#[cfg(test)]
pub(crate) fn end_after_checks(n: Option<usize>) {
    END_AFTER.with(|left| left.set(n));
}

/// One check of the seam: counts down, and is true once the count is spent.
#[cfg(test)]
fn end_by_seam() -> bool {
    END_AFTER.with(|left| match left.get() {
        Some(n) => {
            let n = n.saturating_sub(1);
            left.set(Some(n));
            n == 0
        }
        None => false,
    })
}

/// Raw mode taken at the start of the app, before its first read. Dropping it puts the found modes back (a no-op
/// when the screen did that already, or while the terminal is lent), so every way out of `run_app` before the screen
/// is entered gives the shell a terminal that shows what is typed. [`Screen::enter`] finds raw mode on, and keeps it.
/// The modes it takes it from are read first ([`super::note_found_modes`]), once for the run.
struct EarlyRaw;

impl EarlyRaw {
    fn take() -> EarlyRaw {
        let _ = super::enter_raw();
        EarlyRaw
    }
}

impl Drop for EarlyRaw {
    fn drop(&mut self) {
        // Not after a lent end: the terminal is the shell's or the client's then (raw mode is off, and this does nothing).
        super::leave_raw(super::found_modes().as_ref());
    }
}

/// Runs the app until the user leaves, and says how: [`AppEnd::Back`] or [`AppEnd::Leave`].
///
/// `came_from` is the pane of the row the screen opens on (the one you came out of), when there is
/// one; else the cursor opens on the active pane of the session attached most lately.
///
/// `go` is where `taw app --go` was asked to go: the machine is gone into before the first frame
/// ([`Feed::go_first`]), and the list is what comes back, or what stays with the words when it cannot be.
///
/// The machines come from the config the way `taw machine list` reads them. A `[machines]` table that
/// does not load starts the app with none, and its words are the first thing the screen says.
pub fn run_app(
    tmux: &Tmux,
    cfg: &Config,
    paths: &Paths,
    taw_bin: &Path,
    came_from: Option<String>,
    go: Option<GoTarget>,
    back: Option<&str>,
) -> anyhow::Result<AppEnd> {
    catch_signals();
    start_watchdog(paths);
    // Raw mode before the first read, so that a key typed while the app starts is not echoed onto the plain screen;
    // it waits in the terminal's queue and the list reads it. The alternate screen is entered just before the first
    // frame, as before. Declared before the screen, so that an early error gives the shell its modes back.
    let _early_raw = EarlyRaw::take();
    let resolved = theme::resolve(&cfg.theme.name, &cfg.theme.custom);
    for warning in &resolved.warnings {
        log::warn!("theme: {warning}");
    }
    let settings = overlays::settings_text(cfg, paths, &resolved, taw_bin);
    let first_look = stamp_of(paths);
    let (machines, doubt) = match load_machines(paths) {
        Ok(machines) => (machines, None),
        Err(doubt) => (Vec::new(), Some(doubt.to_string())),
    };
    // Said at start, so an edit elsewhere in a file whose `[machines]` is still bad does not say it again.
    let doubted = doubt.clone();
    // `last` is the session this Mac was in most lately, made for the current directory when there is none: before
    // the machines start, as no machine has to be waited for. A session that cannot be made is the first words.
    let (go, doubt) = match go {
        Some(GoTarget::Last) => match last_target(tmux, cfg, paths, taw_bin) {
            Ok(target) => (Some(target), doubt),
            Err(words) => (None, first_words(Some(words), doubt)),
        },
        go => (go, doubt),
    };
    let server = feed::server_word(tmux);
    let hub = Machines::start(conn_ctx(paths, &server), machines.clone());
    let git = data::GitWorker::new(GIT_TTL);
    let mut feed = Feed {
        tmux,
        cfg,
        paths,
        git,
        hub,
        machines,
        config_watch: ConfigWatch::new(first_look),
        doubted,
        server,
        ssh: Ssh::from_env(),
        local: Local::default(),
        lefts: Vec::new(),
        entering: None,
        walk_said: None,
        toasts: toasts::Toaster::new(paths, taw_bin),
        remote_preview: remote_preview::RemotePreview::default(),
        remote: remote_actions::Rows::default(),
        pasting: super::pasting::Pasting::default(),
        // The record names this process while it runs; an end that was asked for takes it away.
        record: Record::write(paths),
        own_pane: crate::cli::common::current_pane().ok(),
        // The session the doorway's client was in is where the first attach comes from.
        last_attached: back.map(str::to_string),
        before_attached: None,
    };
    // Said once the first frame is drawn, so that its few seconds are not spent starting up.
    let mut doubt = doubt;
    let (mut app, mut screen) = open_going(
        &mut feed,
        cfg,
        resolved.theme,
        settings,
        came_from,
        back.is_some(),
        go.as_ref().map(|target| (target, machine::GO_WAIT)),
        Screen::enter,
    )?;
    // The theme is the one the client's light or dark mode asks for from the first frame (`auto_switch`); `shown` is
    // the name on screen, for the ticks to compare with.
    let mut shown = cfg.theme.name.clone();
    super::follow_theme(cfg, paths, taw_bin, &mut app, &mut shown);
    let mut last_tick = Instant::now();
    let end = loop {
        // Before the frame: an app that is to end has no business drawing, and after a lent end (see
        // [`Feed::go_in`]) the screen is the shell's.
        if must_end(&feed) {
            break AppEnd::Leave;
        }
        screen
            .terminal
            .draw(|frame| view::draw(frame, &mut app))
            .map_err(|e| anyhow::anyhow!("drawing the app: {e}"))?;
        if let Some(words) = doubt.take() {
            app.toast(words);
            continue;
        }

        if event::poll(TICK.saturating_sub(last_tick.elapsed()))? {
            let action = match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => app.on_key(key),
                Event::Mouse(mouse) => app.on_mouse(mouse),
                _ => None,
            };
            if let Some(action) = action {
                feed.perform(taw_bin, &mut app, &mut screen, &action)?;
            }
            feed.follow_preview(tmux, &mut app);
        }
        // The end of a paste that ran meanwhile: its toast comes when it ends.
        feed.say_pasted(&mut app);
        // A signal that came during the poll ends the loop at once.
        if must_end(&feed) {
            break AppEnd::Leave;
        }
        if last_tick.elapsed() >= TICK {
            last_tick = Instant::now();
            feed.tick(tmux, &mut app);
            super::follow_theme(cfg, paths, taw_bin, &mut app, &mut shown);
            feed.settle_remote(&mut app, &mut screen)?;
        }
        if app.quit {
            match app.end.unwrap_or(AppEnd::Back) {
                AppEnd::Leave => break AppEnd::Leave,
                AppEnd::Back => {
                    let Some(pane) = app.came_from().map(str::to_string) else {
                        break AppEnd::Back;
                    };
                    // Back is going in again, where you were.
                    app.quit = false;
                    app.end = None;
                    feed.go_back_in(&mut app, &mut screen, &pane)?;
                }
            }
        }
    };
    // Only an end that was asked for takes the record away. After a crash or an error it stays, for the
    // supervisor, which reads what the record says of the client and then removes it.
    feed.record.remove();
    // Leaving never waits for a paste under way: it runs as a process of its own and finishes on its own.
    Ok(end)
}

/// Enters the screen with `enter` and draws the loading frame, reads this Mac once, builds the app on it and shows
/// the first frame's data from that read ([`Feed::refresh`]), not from a second one. `enter` is a parameter so that
/// a test needs no terminal.
fn open_app<'c, S: Lending>(
    feed: &mut Feed<'_>,
    cfg: &'c Config,
    theme: super::theme::Theme,
    settings: String,
    came_from: Option<String>,
    enter: impl FnOnce() -> anyhow::Result<S>,
) -> anyhow::Result<(App<'c>, S)> {
    // The screen first, saying `loading`: nothing is known yet, and the first read takes as long as tmux takes.
    // An error before this gives the shell its terminal back (the early raw mode); none comes after it.
    let mut screen = enter()?;
    // With `[theme] auto_switch` and a pane of its own, the client's light or dark mode is asked first (one call), so
    // that the frame is drawn in the theme the list will have: no dark and light flash at start. With no pane of its
    // own nothing is asked, and the frame is in `name`'s theme as the list is until its first read says more.
    let theme = match feed.own_pane.as_deref() {
        Some(pane) if cfg.theme.auto_switch => {
            let appearance = data::read_pane_theme(feed.tmux, pane).unwrap_or_default();
            let want = theme::chosen_name(&cfg.theme, theme::Appearance::parse(&appearance));
            theme::resolve(want, &cfg.theme.custom).theme
        }
        _ => theme,
    };
    screen.loading(&theme, view::LOADING);
    // The sessions come from the same read as the rows: one tmux call, not a second listing.
    feed.read_local();
    let last = last_session_pane(&feed.local.sessions, &feed.local.snap);
    let (snap, worktrees) = feed.combined();
    let mut app = App::new(cfg, theme, settings, snap);
    app.set_worktrees(worktrees);
    app.set_zoxide(zoxide_dirs(cfg));
    app.enter_app_mode(came_from, last.as_deref());
    // The first frame is drawn from the read already made, not from a second one.
    feed.refresh(feed.tmux, &mut app);
    Ok((app, screen))
}

/// [`open_app`], then the go `taw app --go` asked for ([`Feed::go_first`], waiting up to the given time for its
/// machine), all before the first frame of the loop is drawn: `run_app` draws its first frame only after this
/// returns, so the go comes first.
#[allow(clippy::too_many_arguments)]
fn open_going<'c, S: Lending>(
    feed: &mut Feed<'_>,
    cfg: &'c Config,
    theme: super::theme::Theme,
    settings: String,
    came_from: Option<String>,
    back_to_tmux: bool,
    go: Option<(&GoTarget, Duration)>,
    enter: impl FnOnce() -> anyhow::Result<S>,
) -> anyhow::Result<(App<'c>, S)> {
    let (mut app, mut screen) = open_app(feed, cfg, theme, settings, came_from, enter)?;
    // Started by the doorway: the keys that end the app say they go back to tmux. Set before the go, whose come-back
    // draws the list.
    app.back_to_tmux = back_to_tmux;
    if let Some((target, wait)) = go {
        feed.go_first(&mut app, &mut screen, target, wait)?;
    }
    Ok((app, screen))
}

/// What this Mac last said, kept for the tick that cannot read it: a failed read keeps the last good
/// one, as the popup does.
#[derive(Default)]
struct Local {
    snap: Snapshot,
    /// The sessions of the read that made `snap`, with the times they were last attached.
    sessions: Vec<SessionInfo>,
    worktrees: Vec<WorktreeRecord>,
}

/// Everything a tick of the app reads, and the machines it holds.
struct Feed<'a> {
    tmux: &'a Tmux,
    cfg: &'a Config,
    paths: &'a Paths,
    git: data::GitWorker,
    hub: Machines,
    /// The machines the hub holds, kept to start it again.
    machines: Vec<Machine>,
    /// Looks at the config file, to pick up an edit of `[machines]` while the app runs ([`Feed::follow_the_config`]).
    config_watch: ConfigWatch,
    /// The words said of the last `[machines]` that could not be told, so that an edit elsewhere in the file
    /// does not say them again.
    doubted: Option<String>,
    /// This Mac's tmux server as the hello says it, or empty while there is none.
    server: String,
    /// The ssh the attaches and the commands on a machine are run through (`TAW_SSH_BIN`), made once.
    ssh: Ssh,
    local: Local,
    /// The attaches that ended on a machine with this app's holder, kept (newest last, at most [`KEPT_LEFTS`])
    /// until an attach reads them: a line can come while the client still runs. The machine is its place in
    /// `[machines]`.
    lefts: Vec<(usize, Left)>,
    /// What the running attach of a machine watches for, to tell whether it went in ([`machine::Entering`]).
    entering: Option<machine::Entering>,
    /// The walk this app last said, and when ([`Feed::say_walk`]).
    walk_said: Option<(Vec<String>, Instant)>,
    /// What the toasts need: this Mac's events tail, the top line's words, who was live.
    toasts: toasts::Toaster,
    /// The reads of the pane under the cursor when it is a machine's ([`remote_preview`]).
    remote_preview: remote_preview::RemotePreview,
    /// The verbs sent to a machine's rows that it has not answered ([`remote_actions`]).
    remote: remote_actions::Rows,
    /// The paste of an image under way, run off the screen's thread ([`super::pasting`]).
    pasting: super::pasting::Pasting,
    record: Record,
    /// The pane this app runs in (`$TMUX_PANE`), whose client's light or dark mode `[theme] auto_switch` follows; `None`
    /// outside tmux, where the app keeps `[theme] name`.
    own_pane: Option<String>,
    /// The session this app's client was last in on this Mac (at the start, the one the doorway's client was in): the
    /// next attach goes through it, so that its client has it as its last session and prefix + L goes back. After an
    /// attach it is the session of the pane the popup key sent the client back from, which is not the one attached
    /// when the person moved in tmux.
    last_attached: Option<String>,
    /// The session the client was in before [`Feed::last_attached`] (the client's own last session when the popup key
    /// said it, an id or `=name`): the next attach goes through it when its target is `last_attached` itself (a client
    /// cannot come from the session it lands on) or `last_attached` is gone.
    before_attached: Option<String>,
}

/// How long this Mac's walk file is left as it is when the walk has not changed: the notification key takes
/// a walk younger than 15 s, so it is written again well before that.
const WALK_FILE_EVERY: Duration = Duration::from_secs(5);

/// What the app owes the machines and the walk file about the walk it has now.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum WalkDue {
    /// The walk is what was said lately.
    Nothing,
    /// The walk is what was said, but this Mac's file is due to be written again.
    File,
    /// The walk changed (or none was said): said to every machine, and this Mac's file is written.
    Send,
}

/// Whether `stops` is to be said, judged against `said` (the walk last said and when): on a change, not on
/// every tick. The machines hear it again with every lease line ([`Machines::send_walk`] keeps it), so only
/// this Mac's own file is written again while the walk is unchanged.
fn walk_due(said: Option<&(Vec<String>, Instant)>, stops: &[String], now: Instant) -> WalkDue {
    match said {
        Some((last, _)) if last != stops => WalkDue::Send,
        Some((_, at)) if now.duration_since(*at) >= WALK_FILE_EVERY => WalkDue::File,
        Some(_) => WalkDue::Nothing,
        None => WalkDue::Send,
    }
}

/// What an attach that ended leaves to do.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Step {
    /// Nothing: the list is back (or the app is to end).
    Done,
    /// Go to `go` at once: the `left` line of the client that ended carried it. `pane` is the pane that line
    /// names (in the app's names), where the cursor goes if `go` cannot be gone to.
    Go { go: String, pane: Option<String> },
}

/// How many `left` lines of this app the feed keeps: one is expected for each attach, and what is kept is
/// cleared before the next.
const KEPT_LEFTS: usize = 16;

/// What the app logs (at `TAW_LOG=info`) when it read the config after an edit and `[machines]` was as it was.
pub const CONFIG_UNCHANGED_LOG: &str = "the config was read: [machines] is as it was";

/// What a connection needs, with `server` as this Mac's own tmux server (empty when none runs).
fn conn_ctx(paths: &Paths, server: &str) -> ConnCtx {
    ConnCtx {
        ssh: Ssh::from_env(),
        paths: paths.clone(),
        holder: conn::holder_word(),
        timing: Timing::default(),
        local_server: Some(server.to_string()).filter(|word| !word.is_empty()),
    }
}

impl Feed<'_> {
    /// This Mac's sessions and closed worktrees. No tmux server is an empty list, not an error, and
    /// the snapshot has no current or previous session: the app has no client whose they would be.
    fn read_local(&mut self) {
        // With `[theme] auto_switch` and a pane of its own, the theme of the client that shows this pane comes in the
        // same tmux call as the list (`Snapshot::client_theme`); otherwise none is asked.
        match data::build_without_client(self.tmux, self.cfg, &self.git, self.own_pane.as_deref()) {
            Ok((snap, sessions)) => {
                self.local.snap = for_app(snap);
                self.local.sessions = sessions;
            }
            Err(err) => {
                if !crate::tmux::no_server(&err) {
                    log::debug!("the app's refresh failed, keeping the last snapshot: {err:#}");
                } else {
                    self.local.snap = Snapshot::default();
                    self.local.sessions = Vec::new();
                    // The word it had is of a server that is gone: the next one is read when it is up, and
                    // the connections start again with it ([`Feed::follow_the_server`]).
                    self.server.clear();
                }
            }
        }
        match crate::session::worktree::list(self.tmux, self.paths) {
            Ok(worktrees) => self.local.worktrees = worktrees,
            Err(err) => log::debug!("listing worktrees for the app failed: {err:#}"),
        }
    }

    /// The rows and the closed worktrees the screen shows: this Mac's with the machines' added.
    /// Both merges, every time.
    fn combined(&self) -> (Snapshot, Vec<WorktreeRecord>) {
        combine(&self.local, &self.hub.views(), files::now_ms())
    }

    /// Reads again and shows it, with the preview of the row the cursor is on.
    fn show(&mut self, tmux: &Tmux, app: &mut App) {
        self.read_local();
        self.refresh(tmux, app);
    }

    /// [`Feed::show`] with the cursor put on `pane` (a filter that was typed is closed either way) before the
    /// preview is taken: the preview is the one of the row the cursor ends on, in the one capture, never the one of
    /// the row it was on before.
    fn show_at(&mut self, app: &mut App, pane: Option<String>) {
        self.read_local();
        self.refresh_data(app);
        app.enter_app_mode(pane, None);
        self.refresh_preview(self.tmux, app);
    }

    /// Shows what was read last (this Mac's from [`Feed::read_local`], the machines' as they are now), with
    /// the preview of the row the cursor is on. Reads nothing of this Mac.
    fn refresh(&mut self, tmux: &Tmux, app: &mut App) {
        self.refresh_data(app);
        self.refresh_preview(tmux, app);
    }

    /// The rows of [`Feed::refresh`], without the preview: for a caller that moves the cursor before the preview is
    /// taken ([`Feed::show_at`]).
    fn refresh_data(&mut self, app: &mut App) {
        let (snap, worktrees) = self.combined();
        self.say_walk(&snap, Instant::now());
        for words in self.toasts.no_session_news(&snap) {
            app.toast(words);
        }
        app.set_data(Some(snap), Some(worktrees));
    }

    /// The preview of the row the cursor is on, as [`Feed::refresh`] takes it after the rows.
    fn refresh_preview(&mut self, tmux: &Tmux, app: &mut App) {
        if app.preview_remote_pane().is_some() {
            self.step_remote_preview(app);
            return;
        }
        // A read of a machine's pane in flight is ended: the cursor is not on a machine's pane.
        self.remote_preview.follow(app, Instant::now());
        let pane = app.preview_pane();
        let text = capture_preview(tmux, pane.as_deref());
        app.set_preview(pane, text);
    }

    /// The preview of the pane of a machine under the cursor: its read is started and its reply taken
    /// ([`remote_preview::RemotePreview::step`]), on a thread of its own. Called once a tick.
    fn step_remote_preview(&mut self, app: &mut App) {
        let (ssh, paths, machines) = (&self.ssh, self.paths, &self.machines);
        self.remote_preview
            .step(app, Instant::now(), &mut |name, raw, stop| {
                let machine = machines.iter().find(|machine| machine.name == name)?;
                remote_preview::launch(ssh, paths, machine, raw, stop)
            });
    }

    /// What follows a key: the preview of the cursor row's pane. A machine's pane is only switched to (its read
    /// comes with the tick, so a held key is not a read per key); this Mac's is captured as the popup does.
    fn follow_preview(&mut self, tmux: &Tmux, app: &mut App) {
        if app.preview_remote_pane().is_some() {
            if app.show_preview {
                self.remote_preview.follow(app, Instant::now());
            }
        } else {
            self.remote_preview.follow(app, Instant::now());
            follow_preview(tmux, app);
        }
    }

    /// Says the walk of `snap` to every machine when it changed, and writes this Mac's walk file (`you` empty:
    /// this Mac's ids are bare in it) when it changed or is due again. With no `[machines]` nothing is said and
    /// no file is written. A machine that is this Mac's own server is not told: its walk file is this one.
    ///
    /// `now` is the instant the walk is judged at (the clock is the caller's, so a test does not depend on how long
    /// the machine stalls).
    fn say_walk(&mut self, snap: &Snapshot, now: Instant) {
        if self.machines.is_empty() {
            return;
        }
        let stops = walk::stops(snap);
        let due = walk_due(self.walk_said.as_ref(), &stops, now);
        if due == WalkDue::Nothing {
            return;
        }
        if due == WalkDue::Send {
            let views = self.hub.views();
            for (at, machine) in self.machines.iter().enumerate() {
                if views.get(at).is_some_and(|view| view.this_server) {
                    continue;
                }
                self.hub.send_walk(at, &machine.name, &stops);
            }
        }
        files::write_walk(
            self.paths,
            self.record.holder(),
            "",
            &stops,
            files::now_ms(),
        );
        self.walk_said = Some((stops, now));
    }

    /// While a client has the terminal no tick runs, so the walk is looked at here, every
    /// [`WALK_FILE_EVERY`]: what needs you changes while you are away, and the key in the client reads it.
    fn keep_walk(&mut self) {
        if self.machines.is_empty()
            || self
                .walk_said
                .as_ref()
                .is_some_and(|(_, at)| at.elapsed() < WALK_FILE_EVERY)
        {
            return;
        }
        self.read_local();
        let (snap, _) = self.combined();
        self.say_walk(&snap, Instant::now());
    }

    /// While this Mac has no tmux server its word is empty (a read that finds none empties it), and a machine
    /// of `[machines]` that is this Mac itself cannot be told from another. When a server comes up the word is
    /// read and the connections are started again with it (the machines show greyed for the second that takes), so that machine
    /// is not listed twice.
    fn follow_the_server(&mut self, tmux: &Tmux) {
        if !self.server.is_empty() {
            return;
        }
        let word = feed::server_word(tmux);
        if word.is_empty() {
            return;
        }
        if self.machines.is_empty() {
            // No connection to start again, but the hub that takes a later edit of `[machines]` goes on from
            // the word it has: it is given the new one (a keeper with no machines keeps its lock), so that a
            // machine added that is this Mac is known.
            self.hub.know_server(&word);
        } else {
            // The old connections end first: the lock that keeps them is theirs until then.
            drop(std::mem::replace(
                &mut self.hub,
                Machines::start(conn_ctx(self.paths, ""), Vec::new()),
            ));
            self.hub = Machines::start(conn_ctx(self.paths, &word), self.machines.clone());
            // The new connections have heard no walk: the next look says it again, unchanged or not.
            self.walk_said = None;
            // And none of them is connected yet: a machine that was live is not said to have dropped off.
            self.toasts.forget_live();
        }
        self.server = word;
    }

    /// An edit of `[machines]` in the config file, picked up while the app runs. The file is looked at once a
    /// tick, and read when a change has stayed the same for a look. The same list changes nothing. A new list is
    /// given to the hub ([`Machines::replace`]), which keeps the keeper lock and the connections of the machines
    /// that stay; what this app keeps by a machine's place moves with them. A list that cannot be told is said as
    /// the app says it at start, once, and the machines it runs stay.
    fn follow_the_config(&mut self, app: &mut App) {
        if !self.config_watch.settled(stamp_of(self.paths)) {
            return;
        }
        let read = load_machines(self.paths);
        // Looked at again after the read: a file that began to change in between may have been read half
        // written, and is read once it has settled again.
        if !self.config_watch.read_was_of(stamp_of(self.paths)) {
            return;
        }
        match read {
            Err(doubt) => {
                let words = doubt.to_string();
                if self.doubted.as_ref() != Some(&words) {
                    app.toast(words.clone());
                    self.doubted = Some(words);
                }
            }
            Ok(machines) => {
                self.doubted = None;
                if machines == self.machines {
                    log::info!("{CONFIG_UNCHANGED_LOG}");
                    return;
                }
                let now_of = self.hub.replace(machines.clone());
                self.lefts = std::mem::take(&mut self.lefts)
                    .into_iter()
                    .filter_map(|(at, left)| Some((now_of.get(at).copied().flatten()?, left)))
                    .collect();
                self.toasts.machines_changed(&now_of, &machines);
                self.machines = machines;
                // The connections that are new have heard no walk, and the places moved: said again.
                self.walk_said = None;
            }
        }
    }

    /// One tick: the connections move on, then the screen is read again.
    fn tick(&mut self, tmux: &Tmux, app: &mut App) {
        self.follow_the_server(tmux);
        self.follow_the_config(app);
        self.hub.poll(Instant::now());
        self.take_announced();
        self.say_toasts(app);
        self.show(tmux, app);
    }

    /// Takes what the machines announced since the last call, so that it does not pile up in an app that runs
    /// for days. The toasts are delivered where the person is ([`Feed::announce_toasts`]); a `left` line that is
    /// addressed to this app is kept ([`KEPT_LEFTS`] of them), the others are another app's and are dropped.
    fn take_announced(&mut self) {
        self.announce_toasts();
        self.see_entering();
        for (machine, left) in self.hub.lefts() {
            if left.holder != self.record.holder() {
                continue;
            }
            if self.lefts.len() == KEPT_LEFTS {
                self.lefts.remove(0);
            }
            self.lefts.push((machine, left));
        }
    }

    /// The toast of a paste that has ended since the last look, if one has.
    fn say_pasted(&mut self, app: &mut App) {
        if let Some(words) = self.pasting.poll() {
            app.toast(words);
        }
    }

    /// Runs one action of the screen. A landing goes in on this Mac ([`Feed::go_in`]); the rest (a
    /// rename, a close, a prompt) act on this Mac's tmux as the popup's do.
    fn perform(
        &mut self,
        taw_bin: &Path,
        app: &mut App,
        screen: &mut impl Lending,
        action: &actions::Action,
    ) -> anyhow::Result<()> {
        // An action on a machine's row is that machine's to do: this Mac's tmux and hooks are not asked.
        if let Some((machine, raw)) = remote_actions::unprefixed(action) {
            self.perform_remote(app, &machine, &raw, action);
            return Ok(());
        }
        // A session made on a machine is that machine's taw's to make, over ssh: this Mac's is not asked.
        if let actions::Action::NewRemoteSession { machine, .. } = action {
            self.perform_remote(app, machine, action, action);
            return Ok(());
        }
        // The paste-image key runs in the background, here or on a machine (the image is sent over its ssh): the
        // screen keeps drawing and taking keys, and the toast comes when the paste ends ([`Feed::say_pasted`]).
        if let actions::Action::PasteImage { pane } = action {
            self.pasting
                .press(self.tmux, self.paths, pane, |words| app.toast(words));
            self.show(self.tmux, app);
            return Ok(());
        }
        // With machines the next stop is read off the list's own snapshot, across them all, this Mac's first,
        // and gone to the way Enter on its row goes. With none it is this Mac's tmux that is asked, as ever.
        if let actions::Action::NextUp { own } = action
            && !self.machines.is_empty()
        {
            match walk::next_after(&app.snap, own.as_deref()) {
                Some(go) => {
                    let step = Step::Go {
                        go,
                        pane: own.clone(),
                    };
                    self.follow_go(app, screen, step)?;
                }
                None => {
                    app.toast(actions::NO_AGENTS);
                    self.show(self.tmux, app);
                }
            }
            return Ok(());
        }
        if lands(action) {
            let active_pane_of = |session: &str| {
                app.snap
                    .spaces
                    .iter()
                    .find(|space| space.session_id == session)
                    .and_then(|space| space.active_pane_id.clone())
            };
            // A machine's row goes in on that machine, never through this Mac's landing.
            if let Some(route) = machine::route(action, active_pane_of) {
                self.go_by_route(app, screen, route)?;
                return Ok(());
            }
            // The landing may make a session or a worktree first: the screen says so before it starts.
            screen.loading(&app.theme, &landing_words(&app.snap, action));
            match actions::land(self.tmux, self.cfg, self.paths, taw_bin, action, &app.home) {
                // What the landing made (a session, a worktree) is in the list when it is back: going in
                // shows it, so it is not read a second time here.
                Ok(landing) => self.go_in(app, screen, landing)?,
                // The screen has said `loading` since before the landing: the list is drawn at once from the one
                // read, the keys typed meanwhile dropped, as a come-back draws it.
                Err(words) => {
                    app.toast(words);
                    self.show(self.tmux, app);
                    self.list_after_hop(app, screen);
                }
            }
            return Ok(());
        }
        let outcome = actions::exec_at(
            self.tmux, self.cfg, self.paths, taw_bin, action, None, &app.home,
        )?;
        if let Some(toast) = outcome.toast {
            app.toast(toast);
        }
        // The action changed tmux, so show the result now rather than a tick later.
        self.show(self.tmux, app);
        if let Some(question) = outcome.ask {
            app.ask(question);
        }
        if app.after_action(action, Instant::now()) {
            // Keys typed while a close ran were typed at its confirmation, not at the tree.
            while event::poll(Duration::ZERO)? {
                let _ = event::read()?;
            }
        }
        Ok(())
    }

    /// Goes in: the screen is given to a `tmux attach` of this Mac's server, run as a child with the
    /// terminal and waited for, and taken back when it ends. The record names the client while it
    /// lives. Coming back, the list is read again, every machine that waits tries now, and a filter that was
    /// typed is closed (the rows are built again). One pane is tried for the cursor: the one tmux named when
    /// the popup key sent the client back or, when it named none, the one you went into (`came_from`, which
    /// Back goes in at again). The cursor moves only when the list draws that pane (or its session); a pane
    /// tmux named that is not drawn is not given up for the other one, and the cursor stays where it was.
    fn go_in(
        &mut self,
        app: &mut App,
        screen: &mut impl Lending,
        landing: actions::Landing,
    ) -> anyhow::Result<()> {
        let step = self.go_in_once(app, screen, landing, None)?;
        self.follow_go(app, screen, step)
    }

    /// One attach of this Mac's tmux, as [`Feed::go_in`] describes it, without what its end sends on: a `left`
    /// line that carries `go` (the key in the client walked on to a stop of another machine) is not acted on
    /// here, and the list is not drawn for it: it comes back as [`Step::Go`].
    ///
    /// `hop` is the pane the cursor goes to when the attach is a hop (the next stop of a walk, after an attach that
    /// ended): a session that is gone then shows the list at once ([`Feed::list_after_hop`]), since the screen says
    /// `loading` only because of that attach. `None` for the first attach, from the list, whose gone session also draws the list at once.
    fn go_in_once(
        &mut self,
        app: &mut App,
        screen: &mut impl Lending,
        landing: actions::Landing,
        hop: Option<Option<String>>,
    ) -> anyhow::Result<Step> {
        // The screen says `loading <session>` before anything is asked of tmux: nothing of the list stays on it
        // while the app makes its calls and hands the terminal over.
        screen.loading(&app.theme, &going_words(&app.snap, &landing.target));
        // A session that went while the list was on the screen is told here, in words, before the screen
        // is given away; `tmux attach` would say only that it exited 1 (its reason goes to the log). One call
        // asks whether the target is there, its id, and whether the session came from and the one before it are there.
        let landed = crate::cli::open::landed_through(
            self.tmux,
            &landing.target,
            self.last_attached.as_deref(),
            self.before_attached.as_deref(),
        );
        if landed.target_id.is_none() {
            app.toast("that session is gone");
            // Back landed here at its own pane, and that pane went with its session: the next Back is
            // the end of the app, not a second "that pane is gone".
            if landing.pane.is_some() && app.came_from() == landing.pane.as_deref() {
                app.forget_came_from();
            }
            match hop {
                Some(pane) => {
                    self.show_at(app, pane);
                    self.list_after_hop(app, screen);
                }
                None => {
                    self.show(self.tmux, app);
                    self.list_after_hop(app, screen);
                }
            }
            return Ok(Step::Done);
        }
        // What was written before this is not news: the key back writes its line after the attach starts.
        let mut tail = files::EventTail::at_end(self.paths);
        // A new client has no last session: it is attached to the session the person came from and switched to
        // the target in the same command line, so that prefix + L goes back to it.
        let came_from = self.came_from(&landed, &landing.target);
        let came_from = came_from.as_deref();
        let mut command = crate::cli::open::attach_from(self.tmux, came_from, &landing.target);
        // Kept by its id: a name can be renamed, and the name given to another session.
        let target_id = landed.target_id;
        self.last_attached = target_id.clone();
        let through_came_from = came_from.is_some();
        // tmux's client prints its exit line (`[detached (from session api)]`) on its standard output, which is the
        // terminal the list is drawn on again, so the line showed until the list's first frame. The client draws
        // through its standard input and says what went wrong on its standard error: only the line is held back,
        // in a pipe ([`ClientOutput`] says when this app reads it).
        let mut client_output = ClientOutput::on(&mut command);
        let holder = self.record.holder().to_string();
        // The terminal is the client's while it runs. The wait for the line comes after the screen is back
        // (raw, so no key is echoed and none ends or stops the app): the line comes before the client goes,
        // so it is there already, and a client that ended another way has none, and a short wait is how
        // that is told. An app that was asked to end does not wait.
        let supervisor = self.record.supervisor();
        let theme = app.theme;
        let (ended, back_in) = lend_through(
            screen,
            || {
                let ended = self.attach(command, "", Some(&mut client_output));
                let ending = is_ending(
                    signalled(),
                    self.record.orphaned(),
                    terminal_is_there(libc::STDIN_FILENO),
                );
                if attach_again_plain(
                    through_came_from,
                    &ended,
                    ending,
                    || {
                        came_from.is_some_and(|from| {
                            self.tmux.run_ok(&["has-session", "-t", from]).is_err()
                        })
                    },
                    || {
                        self.tmux
                            .run_ok(&["has-session", "-t", &landing.target])
                            .is_ok()
                    },
                ) {
                    let mut plain = crate::cli::open::attach_to(self.tmux, &landing.target);
                    client_output = ClientOutput::on(&mut plain);
                    return self.attach(plain, "", Some(&mut client_output));
                }
                ended
            },
            // The client was ended for a signal or a gone supervisor (`wait_for`): the screen is not taken back.
            ending(supervisor),
            // The screen is back and says `loading` until the list is read. This Mac's key back writes its line
            // before it detaches the client, so the line is in the file already when the client has ended: it is
            // looked for once, and a client that ended another way (a plain detach) has none and costs no wait.
            |screen| {
                screen.loading(&theme, view::LOADING);
                left_line(&mut tail, &holder, Duration::ZERO)
            },
        )?;
        let back_in = back_in.flatten();
        self.left_from(back_in.as_ref(), target_id, came_from);
        if signalled() || self.record.orphaned() {
            // When the screen was not taken back (`lend_through` skipped it) it is the shell's now; when the
            // client ended by itself and the screen was taken back before the signal came, it is still the app's.
            // Either way nothing more is drawn: the loop's first look, before it draws again, sees the flag or
            // the gone supervisor and ends the app, and the end puts away what is still the app's.
            if signalled() {
                // The person is not going back to the list but to the shell, and the client's line (`[lost tty]`,
                // `[terminated]`) is what says why: it goes on the terminal as the client wrote it.
                client_output.put_on_terminal();
            }
            return Ok(Step::Done);
        }
        let failure = match ended {
            Ok(status) if !status.success() => Some(format!("tmux ended the attach with {status}")),
            Ok(_) => None,
            Err(words) => Some(words),
        };
        // The person went into a session of this Mac's (the attach ended cleanly, or its client sent a line): a
        // wait to go into a session a machine made for `n` is over, so the app does not go there on its own when
        // it is back. Its toast stays.
        if failure.is_none() || back_in.is_some() {
            self.remote.went_in_somewhere();
        }
        // A line that says where to go next is acted on at once, with the list not drawn: the person pressed
        // the key to go on, and what they were in is not a place to come back to.
        if failure.is_none()
            && let Some(left) = back_in.as_ref()
            && let Some(go) = left.go.as_deref()
        {
            return Ok(Step::Go {
                go: go.to_string(),
                pane: Some(left.pane.clone()).filter(|pane| !pane.is_empty()),
            });
        }
        // With no pane to come back to (tmux named none) the filter is still closed and the pane of an
        // earlier visit is still forgotten.
        let pane = back_in
            .map(|left| left.pane)
            .filter(|pane| !pane.is_empty())
            .or(landing.pane);
        self.came_back(
            app,
            screen,
            landing.note.as_deref(),
            failure.as_deref(),
            pane,
        );
        Ok(Step::Done)
    }

    /// The session the next attach, to `target`, goes through ([`Feed::last_attached`]), or, when that is the target
    /// itself or gone, the one before it ([`Feed::before_attached`]); `None` when neither is a live session other than the
    /// target, and the attach is then a plain one. Both are taken: the attach that follows sets them again.
    fn came_from(&mut self, landed: &crate::cli::open::Landed, target: &str) -> Option<String> {
        let last = self.last_attached.take();
        let before = self.before_attached.take();
        if let Some(from) = crate::cli::open::usable_from(last.as_deref(), landed) {
            return Some(from.to_string());
        }
        // The session the client was in is the target, or it is gone: a client that lands there came from the one
        // before it, and with that one gone too (or the target itself) the attach is a plain one. With the session
        // the client was in there, the one before it was read in the same call; a gone one ended that call first, and
        // only then is it asked again.
        let before = before?;
        let landed = if landed.from_id.is_some() {
            crate::cli::open::Landed {
                target_id: landed.target_id.clone(),
                from_id: landed.before_id.clone(),
                before_id: None,
            }
        } else {
            crate::cli::open::landed(self.tmux, target, Some(&before))
        };
        crate::cli::open::usable_from(Some(&before), &landed).map(str::to_string)
    }

    /// Notes where the client of an attach to `target` (its id) was when it ended, for the next attach's
    /// [`Feed::came_from`]. The popup key says the session the client was in and the client's own last session, from
    /// the one call it asks the client in: a person who moved to another session in tmux (the popup, a key) left from
    /// that session, and the next attach goes through it, or through the client's last session when it goes into that
    /// same session, exactly as tmux had them after any number of moves. A key back of a taw from before those two
    /// names the pane only: the session is asked of tmux, and the target is taken as the one before it. With no line
    /// (a plain detach) or a pane that is gone, the client is taken to have stayed on the target, which it came to
    /// from `came_from`.
    fn left_from(
        &mut self,
        back_in: Option<&Left>,
        target: Option<String>,
        came_from: Option<&str>,
    ) {
        let said = back_in
            .and_then(|left| left.session.as_deref())
            .filter(|id| crate::machine::valid_session_id(id))
            .map(str::to_string);
        // A name, kept exact: `=name` never matches another session by its start.
        let last = back_in
            .and_then(|left| left.last.as_deref())
            .filter(|name| !name.is_empty())
            .map(|name| format!("={name}"));
        let exact = said.is_some();
        let at = said.or_else(|| {
            back_in
                .map(|left| left.pane.as_str())
                .filter(|pane| crate::machine::valid_tmux_id(pane) && pane.starts_with('%'))
                .and_then(|pane| {
                    self.tmux
                        .run(&["display-message", "-p", "-t", pane, "#{session_id}"])
                        .ok()
                })
                .map(|id| id.trim().to_string())
                .filter(|id| crate::machine::valid_session_id(id))
        });
        match at {
            Some(at) if target.as_deref() != Some(at.as_str()) => {
                self.before_attached = if exact { last } else { target };
                self.last_attached = Some(at);
            }
            Some(_) if exact => {
                self.before_attached = last;
                self.last_attached = target;
            }
            _ => {
                self.before_attached = came_from.map(str::to_string);
                self.last_attached = target;
            }
        }
    }

    /// Acts on what the attaches that just ended left to do, one hop at a time, until one leaves nothing: each
    /// hop is a key the person pressed in a client, so the chain is as long as they press and no longer, and it
    /// is a loop so that a long walk takes no stack.
    pub(super) fn follow_go(
        &mut self,
        app: &mut App,
        screen: &mut impl Lending,
        mut step: Step,
    ) -> anyhow::Result<()> {
        while let Step::Go { go, pane } = step {
            // Every hop looks first, this Mac's as well as a machine's: a hop lends the terminal to a client, and
            // a signal or a gone supervisor means the terminal is the shell's now.
            if must_end(self) {
                return Ok(());
            }
            step = self.go_to(app, screen, &go, pane)?;
        }
        Ok(())
    }

    /// Goes to the stop `go` (the app's name for it: `%7` is this Mac's pane, `studio:%16` a machine's), the way
    /// Enter on its row goes. `pane` is the pane (in the app's names) the person was in, where the cursor goes
    /// when the stop cannot be gone to: the usual toast words say why, and the list is shown.
    fn go_to(
        &mut self,
        app: &mut App,
        screen: &mut impl Lending,
        go: &str,
        pane: Option<String>,
    ) -> anyhow::Result<Step> {
        match crate::machine::split_id(go) {
            (Some(machine), raw) => {
                let (went, step) =
                    self.go_into_machine_once(app, screen, machine, raw, Some(raw), None)?;
                if went == machine::Went::Refused {
                    // The refusal showed the list's rows with the toast; the cursor moves to the pane now, and the
                    // preview follows it.
                    app.enter_app_mode(pane, None);
                    self.follow_preview(self.tmux, app);
                    self.list_after_hop(app, screen);
                }
                Ok(step)
            }
            (None, raw) => {
                let landing = (crate::machine::valid_tmux_id(raw) && raw.starts_with('%'))
                    .then(|| actions::land_on_pane(self.tmux, raw))
                    .flatten();
                match landing {
                    Some(landing) => self.go_in_once(app, screen, landing, Some(pane)),
                    None => {
                        app.toast(if crate::machine::valid_tmux_id(raw) {
                            "that pane is gone"
                        } else {
                            crate::machine::words::NOTHING_TO_GO_IN_TO
                        });
                        self.show_at(app, pane);
                        self.list_after_hop(app, screen);
                        Ok(Step::Done)
                    }
                }
            }
        }
    }

    /// A hop that was refused after an attach, a first attach whose session was gone and a landing that failed have
    /// the list drawn at once, as [`Feed::came_back`] draws it: the screen says `loading` from the attach, no read
    /// comes before the draw (the loop's tick, due after a long attach, would read first), and keys typed
    /// meanwhile were aimed at nothing.
    fn list_after_hop(&mut self, app: &mut App, screen: &mut impl Lending) {
        screen.drain();
        screen.list(app);
    }

    /// Back is going in again, at `pane`, the one you came out of: a machine's pane (`studio:%16`) is gone into on
    /// that machine, this Mac's through its own tmux. A pane that cannot be gone into (a machine that is away or
    /// no longer in `[machines]`, a pane or session that is gone) is told in a toast and forgotten, so that the
    /// next Back ends the app and does not say it again.
    fn go_back_in(
        &mut self,
        app: &mut App,
        screen: &mut impl Lending,
        pane: &str,
    ) -> anyhow::Result<()> {
        if let (Some(name), raw) = crate::machine::split_id(pane) {
            let went = self.go_into_machine(app, screen, name, raw, Some(raw), None)?;
            if went != machine::Went::Attached {
                app.forget_came_from();
            }
            return Ok(());
        }
        // The list stays up for no tmux call: the screen says where it goes before it asks for the pane.
        screen.loading(&app.theme, &going_words(&app.snap, pane));
        match actions::land_on_pane(self.tmux, pane) {
            Some(landing) => self.go_in(app, screen, landing)?,
            None => {
                app.toast("that pane is gone");
                app.forget_came_from();
            }
        }
        Ok(())
    }

    /// What the app does when it is back from an attach, of this Mac's or a machine's: says why the attach ended
    /// badly, with the note in front of it ([`back_words`]; nothing of the note after an attach that went in),
    /// shows the list read again, lets every machine that waits try now, and puts the cursor on `pane` (a filter
    /// that was typed is closed either way). The list is drawn here, the moment the read is in: the loop's tick,
    /// which a long attach has made due, would read a second time before its draw.
    fn came_back(
        &mut self,
        app: &mut App,
        screen: &mut impl Lending,
        note: Option<&str>,
        failure: Option<&str>,
        pane: Option<String>,
    ) {
        if let Some(words) = back_words(note, failure) {
            app.toast(words);
        }
        self.show_at(app, pane);
        self.hub.wake();
        // Keys typed while the screen said `loading` were aimed at nothing: they are dropped now that the read is
        // in, right before the list shows (the drains before it left what was typed during the read).
        screen.drain();
        screen.list(app);
    }

    /// Runs `command` on the terminal and waits, with the record saying which client it is. The wait keeps
    /// the machines moving ([`Feed::wait_for`]), and ends early when a signal was passed on or the supervisor is gone.
    /// `output` is the pipe the client's standard output is (see [`Feed::wait_for`] for what is done with it).
    fn attach(
        &mut self,
        mut command: Command,
        inside: &str,
        output: Option<&mut ClientOutput>,
    ) -> Result<std::process::ExitStatus, String> {
        // An old line is never taken for this attach's: neither one kept before nor one still queued in the hub.
        // The hub is polled first, so that what a connection has already read is in the queue and goes with the
        // rest. A line still on the wire (not yet read by a connection thread) cannot be told apart this way.
        self.hub.poll(Instant::now());
        self.take_announced();
        self.lefts.clear();
        let child = command
            .spawn()
            .map_err(|err| format!("could not attach: {err}"))?;
        self.record.attached(child.id(), &own_tty(), inside);
        // Ends with this call however the app ends: dropped at the end of it, and a process of its own for the
        // end that runs no code of the app's (`SIGKILL`).
        let _guard = ClientGuard::start(
            child.id() as libc::pid_t,
            self.record.supervisor(),
            is_remote(inside),
        );
        // What was taken just now was for the list: the person is not there. A toast taken in the tick of
        // the person's Enter is therefore not shown anywhere (accepted: it is one tick).
        self.toasts.forget_top();
        let ended = self.wait_for(child.id(), is_remote(inside), output);
        // The machines are looked at once more while the person is still inside: a machine that went away
        // with the attach is no machine that dropped off after it.
        self.hub.poll(Instant::now());
        self.take_announced();
        self.record.detached();
        ended
    }

    /// Waits for the attach `pid`, the way the supervisor waits for its child (a stopped client is set going
    /// again), and every [`WAIT_LOOK`] lets the machines move on with no drawing: the keeper offers its
    /// lease and writes its files, so the followers do not take the machines for gone while a client is
    /// attached. The wait is the one owner of ending the client: a signal passed on ends it, and so does a
    /// supervisor that is gone, and the client is told to end as well ([`end_the_client`]). `remote` says the
    /// client is an ssh: see [`end_and_put_away`].
    ///
    /// `output` is the pipe that is the client's standard output, when it has one. What is in it is copied to the
    /// terminal as it comes, at every look and once more when the client has ended ([`ClientOutput::look`],
    /// [`ClientOutput::finish`]): a `detach-client -E` command, or a `lock-command`, which tmux runs in the client's
    /// own process, writes there while the client runs. The one thing held back is tmux's own exit line, which it
    /// writes as the client ends ([`ClientOutput`] says how it is told).
    fn wait_for(
        &mut self,
        pid: u32,
        remote: bool,
        output: Option<&mut ClientOutput>,
    ) -> Result<std::process::ExitStatus, String> {
        self.wait_for_under(pid, remote, output, signalled)
    }

    /// [`Feed::wait_for`] with the answer to "was the app asked to end" given, so that a test can say it.
    fn wait_for_under(
        &mut self,
        pid: u32,
        remote: bool,
        mut output: Option<&mut ClientOutput>,
        signalled: impl Fn() -> bool,
    ) -> Result<std::process::ExitStatus, String> {
        use std::os::unix::process::ExitStatusExt;
        let pid = pid as libc::pid_t;
        let mut ran_at = Instant::now();
        loop {
            let mut status: libc::c_int = 0;
            // SAFETY: `waitpid` of the client this process started and has not reaped, with a status of its
            // own to write to. `Child` is never asked to wait for it again.
            let waited =
                unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG | libc::WUNTRACED) };
            if waited == 0 {
                // The client was seen running now: a held line is let go only by a look that saw it run.
                ran_at = Instant::now();
            }
            if waited == pid {
                if libc::WIFSTOPPED(status) {
                    // SAFETY: `kill` of the client that has just been seen stopped, so not yet reaped.
                    unsafe { libc::kill(pid, libc::SIGCONT) };
                    continue;
                }
                if let Some(output) = output.as_mut() {
                    // A client reaped while the app ends on a signal keeps its held line for the shell's prompt.
                    output.finish(libc::STDOUT_FILENO, signalled());
                }
                return Ok(std::process::ExitStatus::from_raw(status));
            }
            if waited < 0
                && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                return Err("could not wait for the attach".to_string());
            }
            if signalled() {
                // The client has the terminal, and a signal to this app hangs nothing up that it would notice:
                // it is told the same, so that it detaches, and is waited for (it is this app's child). The
                // screen is not taken back over a client that has just been told to end.
                end_and_put_away(pid, the_signal(), remote);
                return Err("the app was asked to end".to_string());
            }
            if self.record.orphaned() {
                // The supervisor is gone, so the terminal's program has gone: the client is hung up the way a
                // closed terminal would, and this is the one place that ends it (the watchdog never does).
                end_and_put_away(pid, libc::SIGHUP, remote);
                return Err("the app's supervisor is gone".to_string());
            }
            self.hub.poll(Instant::now());
            // What the machines announce is taken as the tick takes it: a line of the machine this client is
            // attached to arrives while the client still runs.
            self.take_announced();
            self.keep_walk();
            match output.as_mut() {
                // What the program writes is shown as it comes: the wait is for the pipe, up to one look.
                Some(output) => output.look(libc::STDOUT_FILENO, WAIT_LOOK, ran_at),
                None => std::thread::sleep(WAIT_LOOK),
            }
        }
    }
}

/// The most of a client's standard output that is kept: its exit line is one short line.
const CLIENT_OUTPUT_CAP: usize = 4096;

/// What a tmux client of this Mac writes on its standard output while it has the terminal. The client writes into a
/// pipe instead of the terminal, and this app reads the pipe as it comes (at every look of [`Feed::wait_for`], and
/// once more when the client is reaped) and copies what it reads to the terminal, because a program is writing there:
/// the command of a `detach-client -E`, or a `lock-command`. The one thing held back is tmux's own exit line
/// (`[detached (from session api)]`), which it writes as the client ends: `[`, one of its exit messages, `]` and a
/// newline. The held part is the end of what was read, from the earliest `[` of the last line on from which that end
/// is such a line (its newline there or not yet) or the start of one cut short by a read bound (`[deta`), at most
/// [`EXIT_LINE_BYTES`] long; a `[` right after an ESC byte never starts it. Everything else is written as it comes: a
/// program's own `[ok]`, an escape sequence such as `\e[0m`, a progress bar, a prompt such as `Enter [1-3]: `. When
/// more bytes follow, the rule is applied again to the new end. The held part is written once a `waitpid` made at
/// least a look after it began still found the client running (tmux ends at once after its exit line, so a part that
/// stays is a program's); time alone never lets it go. When the client ends with it still waiting it is dropped, so it
/// is not shown while the list is drawn again, and is shown when the app ends on a signal and the shell is next
/// ([`ClientOutput::put_on_terminal`]). The read end is non-blocking: a process that kept the
/// write end open (a client replaced by the command of `detach-client -E`, and the children of that command) cannot
/// hold the app, and a program that writes more than a pipe holds does not stop.
struct ClientOutput {
    read: Option<std::io::PipeReader>,
    /// A write to the terminal failed (it hung up): the pipe is only drained from then on, so that the program does
    /// not stop, and nothing spins on writes that fail at once.
    terminal_gone: bool,
    /// What was read from the pipe and is not yet written to the terminal: at most one read chunk. Nothing more is
    /// read from the pipe while it is not empty, so that a terminal that takes nothing (output paused) stops the
    /// program on a full pipe, as it would on the terminal itself, and holds no loop.
    tail: Vec<u8>,
    /// The line that waits (see above), and since when. Empty when nothing waits.
    held: Vec<u8>,
    held_since: Option<Instant>,
    /// The last byte queued for the terminal before the line that waits (`None` before the first): a `[` that comes
    /// first in a read is an escape sequence's when it is an ESC.
    queued_last: Option<u8>,
    /// The terminal opened again by its name, for the copy to write through: a description of its own, non-blocking,
    /// so that the flags of the one the program shares are not touched. Opened at the first write; closed with this.
    own: Option<std::os::fd::OwnedFd>,
    own_tried: bool,
    /// When the pipe was first seen hung up with nothing in it, while the client still runs: a client ends within a
    /// few milliseconds of closing its output, so only a hang-up younger than one look is waited for in steps.
    /// One that has lasted longer is a client that keeps running with no output pipe (a program that was run in
    /// its place, in the client's process), and is looked at once a look.
    hung_up_since: Option<Instant>,
}

/// Whether the app is ending as its first attach returns: it was signalled, its supervisor is gone, or its
/// terminal is gone (a closed terminal can end the client before the app's own hang-up arrives, and a client
/// started on it would attach for a moment before it read the hang-up).
fn is_ending(signalled: bool, orphaned: bool, terminal_there: bool) -> bool {
    signalled || orphaned || !terminal_there
}

/// Whether an attach that went in through the session the person came from is made again as a plain attach to the
/// target: it failed because the session came from was closed between the look at it and the attach (which stops
/// the command list before it reaches the target), so that session is gone now, and the target is still there. A
/// hang-up or a TERM (`ending`: the app is ending, and a closed terminal is not one to attach anything on), a
/// failure to start the client, a client that ended well, a came-from that is still there and a target that is
/// gone are not.
fn attach_again_plain(
    through_came_from: bool,
    ended: &Result<std::process::ExitStatus, String>,
    ending: bool,
    came_from_is_gone: impl FnOnce() -> bool,
    target_is_there: impl FnOnce() -> bool,
) -> bool {
    through_came_from
        && matches!(ended, Ok(status) if !status.success())
        && !ending
        && came_from_is_gone()
        && target_is_there()
}

/// The longest tmux exit line that is held, its newline included.
const EXIT_LINE_BYTES: usize = 512;

/// What one write to the terminal takes at most: a terminal that reports it can be written takes this much at the
/// usual speeds, with room for each newline to become two bytes. A write of more than the terminal takes would block
/// the loop until it takes the rest.
const TERMINAL_WRITE_BYTES: usize = 256;

/// What one write to the terminal came to.
#[derive(Debug, PartialEq, Eq)]
enum Wrote {
    /// Some bytes were taken (and are off the tail), or the write was interrupted by a signal: try again.
    Again,
    /// The terminal takes nothing now (`EAGAIN`, `EWOULDBLOCK`): the tail is kept and a later look tries again.
    NotNow,
    /// The terminal is gone: the tail is dropped, and what is read from now on.
    Gone,
}

/// The most one copy of the pipe to the terminal takes while the client runs: one look's worth, so that the loop
/// sees a signal, a gone supervisor and the keeper's lease while a program writes without a pause.
const PUT_THROUGH_LOOK_BYTES: usize = 64 * 1024;

/// The most the last copy takes, once the client is reaped: a background child of the program that still writes
/// holds the write end open, and must not hold the app.
const PUT_THROUGH_REST: usize = 1024 * 1024;

impl ClientOutput {
    /// Sets the standard output of `command` to a pipe and keeps its read end. When no pipe can be made the line is
    /// dropped (standard output to /dev/null) and nothing is kept.
    fn on(command: &mut Command) -> Self {
        let Ok((read, write)) = std::io::pipe() else {
            command.stdout(Stdio::null());
            return Self::over(None);
        };
        // SAFETY: `fcntl` on a descriptor this process owns and has just made.
        let set = unsafe {
            use std::os::fd::AsRawFd;
            let fd = read.as_raw_fd();
            let flags = libc::fcntl(fd, libc::F_GETFL);
            flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
        };
        command.stdout(Stdio::from(write));
        // A read end that is not non-blocking could hold the app: it is dropped, and the line with it.
        Self::over(set.then_some(read))
    }

    fn over(read: Option<std::io::PipeReader>) -> Self {
        Self {
            read,
            terminal_gone: false,
            tail: Vec::new(),
            held: Vec::new(),
            held_since: None,
            queued_last: None,
            own: None,
            own_tried: false,
            hung_up_since: None,
        }
    }

    /// What was written so far, up to [`CLIENT_OUTPUT_CAP`], read until the pipe is empty or ends. Never waits.
    fn taken(&mut self) -> Vec<u8> {
        use std::io::Read;
        let mut kept = Vec::new();
        let Some(read) = self.read.as_mut() else {
            return kept;
        };
        let mut chunk = [0u8; 1024];
        while kept.len() < CLIENT_OUTPUT_CAP {
            let room = (CLIENT_OUTPUT_CAP - kept.len()).min(chunk.len());
            match read.read(&mut chunk[..room]) {
                Ok(0) => break,
                Ok(n) => kept.extend_from_slice(&chunk[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        kept
    }

    /// Copies what is in the pipe to the terminal `terminal` (the app's standard output) as it is read, whole, with
    /// nothing kept past the tail: up to `most` bytes and for up to `within`, and less when the pipe is empty or ends
    /// (it never waits for more than is there). Returns the number of bytes it read from the pipe. The terminal is
    /// never written to unless it reports it can take a write, and each write is short ([`TERMINAL_WRITE_BYTES`]),
    /// so a terminal that takes nothing (output paused, an emulator that stopped reading) holds this for no longer
    /// than `within`: what is not written stays in the tail, which is written first by the next call, and nothing
    /// more is read before it is. A terminal that is gone is not an error (there is nobody to tell): once a write to
    /// it fails, what is read is dropped.
    fn put_through(&mut self, terminal: RawFd, most: usize, within: Duration) -> usize {
        use std::io::Read;
        let started = Instant::now();
        let mut chunk = [0u8; 8192];
        let mut copied = 0;
        loop {
            if !self.write_tail(terminal, started, within) {
                return copied;
            }
            if copied >= most || started.elapsed() >= within {
                return copied;
            }
            let Some(read) = self.read.as_mut() else {
                return copied;
            };
            let room = (most - copied).min(chunk.len());
            match read.read(&mut chunk[..room]) {
                Ok(0) => return copied,
                Ok(n) => {
                    copied += n;
                    self.take_in(&chunk[..n]);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return copied,
            }
        }
    }

    /// What was just read, with the line that waited before it: all of it is queued for the terminal but a trailing
    /// part that may be tmux's exit line ([`exit_line_start`]), which waits (from now, or from when the part that
    /// waited before began, when the new one starts with it). Dropped when the terminal is gone.
    fn take_in(&mut self, chunk: &[u8]) {
        let mut data = std::mem::take(&mut self.held);
        let since = self.held_since.take();
        if self.terminal_gone {
            return;
        }
        data.extend_from_slice(chunk);
        let start = exit_line_start(self.queued_last, &data);
        let (queue, wait) = data.split_at(start);
        self.tail.extend_from_slice(queue);
        if let Some(&last) = queue.last() {
            self.queued_last = Some(last);
        }
        if !wait.is_empty() {
            // The old held bytes are its beginning (`start` is 0 and the part that waited was not empty): the clock
            // runs on, so that a program that writes a `[` and a dot at a time is let go like any other.
            let continued = start == 0 && data.len() > chunk.len();
            self.held = wait.to_vec();
            self.held_since = match since {
                Some(since) if continued => Some(since),
                _ => Some(Instant::now()),
            };
        }
    }

    /// The line that waited is queued for the terminal: it was a program's.
    fn release_held(&mut self) {
        if !self.held.is_empty() && !self.terminal_gone {
            self.queued_last = self.held.last().copied();
            self.tail.append(&mut self.held);
        }
        self.held.clear();
        self.held_since = None;
    }

    /// The descriptor the copy writes through, and whether it is the one this opened: the terminal opened again by its
    /// name (`ttyname`) with `O_WRONLY | O_NOCTTY | O_NONBLOCK | O_CLOEXEC`, a description of its own, so `O_NONBLOCK`
    /// is never on the one the program shares. The given descriptor when the terminal has no name that opens.
    fn writer(&mut self, given: RawFd) -> (RawFd, bool) {
        use std::os::fd::AsRawFd;
        if !self.own_tried {
            self.own_tried = true;
            self.own = open_by_name(given);
        }
        match self.own.as_ref() {
            Some(own) => (own.as_raw_fd(), true),
            None => (given, false),
        }
    }

    /// Writes the tail to `terminal`, after each time the terminal reported it can take a write (waited for as long as is
    /// left of `within`, counted from `started`). Through a description of its own a write is as long as the tail and may
    /// take part of it; through the given descriptor (which the program shares, and may block on) it is a short piece
    /// ([`TERMINAL_WRITE_BYTES`]). False when the terminal did not take it all in time.
    fn write_tail(&mut self, terminal: RawFd, started: Instant, within: Duration) -> bool {
        while !self.tail.is_empty() {
            if self.terminal_gone {
                self.tail.clear();
                break;
            }
            let (fd, own) = self.writer(terminal);
            if !can_write_to(fd, within.saturating_sub(started.elapsed())) {
                return false;
            }
            let piece = if own {
                self.tail.len()
            } else {
                self.tail.len().min(TERMINAL_WRITE_BYTES)
            };
            let written = write_once(fd, &self.tail[..piece]);
            if self.took(written) == Wrote::NotNow {
                return false;
            }
        }
        true
    }

    /// Takes what one write to the terminal came to: the bytes it wrote leave the tail; `EINTR` is for trying again;
    /// `EAGAIN` and `EWOULDBLOCK` mean not now (the program that has the terminal may have set it non-blocking, the
    /// descriptor being shared with it), so the tail stays and the terminal is not given up; any other error is the
    /// terminal's end.
    fn took(&mut self, written: std::io::Result<usize>) -> Wrote {
        match written {
            Ok(n) if n > 0 => {
                self.tail.drain(..n.min(self.tail.len()));
                Wrote::Again
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => Wrote::Again,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Wrote::NotNow,
            _ => {
                self.terminal_gone = true;
                self.tail.clear();
                Wrote::Gone
            }
        }
    }

    /// One look while the client runs: the line that waited a look is written, then one look's worth is copied.
    ///
    /// `ran_at` is when a `waitpid` last found the client still running. The held line is let go only when that
    /// was at least `wait` after the line was read: time alone never lets it go, so a slow look (the machines
    /// read, a busy machine) between the `waitpid` and this look cannot let tmux's exit line out.
    fn look(&mut self, terminal: RawFd, wait: Duration, ran_at: Instant) {
        if self
            .held_since
            .is_some_and(|since| ran_at.saturating_duration_since(since) >= wait)
        {
            self.release_held();
        }
        self.put_through_within(terminal, wait);
    }

    /// The last copy, once the client is reaped: what the pipe holds (bounded), and a line that still waits is
    /// dropped: it was tmux's exit line. With `keep_held` (the app ends on a signal) it is kept instead, for the
    /// line the app puts above the shell's prompt ([`ClientOutput::put_on_terminal`]). What was opened for the
    /// copy is closed.
    fn finish(&mut self, terminal: RawFd, keep_held: bool) {
        self.put_through(terminal, PUT_THROUGH_REST, WAIT_LOOK);
        if !keep_held {
            self.held.clear();
            self.held_since = None;
        }
        self.own = None;
    }

    /// [`ClientOutput::put_through`] of one look's worth, after waiting up to `wait` for the pipe to have something (a
    /// pipe whose writers are all gone is ready at once, with nothing to read, and is then waited for by sleeping).
    /// While a tail is kept the wait is for the terminal to take it instead: the pipe is not read before.
    fn put_through_within(&mut self, terminal: RawFd, wait: Duration) {
        use std::os::fd::AsRawFd;
        if self.terminal_gone {
            self.tail.clear();
        }
        if !self.tail.is_empty() {
            let started = Instant::now();
            self.put_through(terminal, PUT_THROUGH_LOOK_BYTES, wait);
            if !self.tail.is_empty() {
                // Not taken: a terminal that says it can be written and then refuses must not spin the loop.
                std::thread::sleep(wait.saturating_sub(started.elapsed()));
            }
            return;
        }
        let Some(read) = self.read.as_ref() else {
            std::thread::sleep(wait);
            return;
        };
        let mut fds = libc::pollfd {
            fd: read.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd of a descriptor this struct owns.
        let ready = unsafe { libc::poll(&mut fds, 1, wait.as_millis() as libc::c_int) };
        if ready > 0 {
            let copied = if fds.revents & libc::POLLIN != 0 {
                self.put_through(terminal, PUT_THROUGH_LOOK_BYTES, WAIT_LOOK)
            } else {
                0
            };
            if self.terminal_gone {
                // Only drained: a program that writes without a pause is not let to keep the app spinning.
                std::thread::sleep(wait);
            } else if copied == 0 {
                // Hung up with nothing in it: every writer is gone, so nothing will come, and the client is ending
                // or ended. The caller looks for it again in a few milliseconds, not a whole look later, so its end
                // is noticed at once; and not at once again and again, which a poll that answers at once, with
                // `POLLIN` set on macOS and without it on Linux, would make a spin. That is for the first look
                // only: a client still running a look after its hang-up is not ending, and is waited for by whole
                // looks, as a client with a pipe is.
                let since = *self.hung_up_since.get_or_insert_with(Instant::now);
                std::thread::sleep(hung_up_nap(since.elapsed(), wait));
            } else {
                self.hung_up_since = None;
            }
        }
    }

    /// Writes what the client wrote to the terminal on standard output, in one `write(2)`. A terminal that is gone
    /// is not an error here: there is nobody to tell.
    fn put_on_terminal(mut self) {
        let mut line = std::mem::take(&mut self.tail);
        line.append(&mut self.held);
        line.extend(self.taken());
        if line.is_empty() {
            return;
        }
        // SAFETY: `write` of a buffer that is alive, to descriptor 1; a short or failed write is all there is.
        unsafe {
            libc::write(1, line.as_ptr().cast(), line.len());
        }
    }
}

/// Waits up to `within` for `terminal` to report that a write can be made. True too when it reports an error or a hang-up,
/// so that the write that follows tells which: it is the one that names the terminal gone.
fn can_write_to(terminal: RawFd, within: Duration) -> bool {
    // A wait that long is no wait at all (and an `Instant` could not hold it).
    let until = Instant::now() + within.min(Duration::from_secs(3600));
    loop {
        let left = until.saturating_duration_since(Instant::now());
        // Rounded up: a wait of less than a millisecond is not none.
        let millis = left.as_micros().div_ceil(1000).min(i32::MAX as u128) as libc::c_int;
        let mut fds = libc::pollfd {
            fd: terminal,
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one pollfd of a descriptor of the caller.
        let ready = unsafe { libc::poll(&mut fds, 1, millis) };
        if ready > 0 {
            return true;
        }
        if ready == 0 {
            return false;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return true;
        }
    }
}

/// One `write(2)` of `bytes` to `terminal`: how many it took, or the error.
fn write_once(terminal: RawFd, bytes: &[u8]) -> std::io::Result<usize> {
    // SAFETY: `write` of a buffer that is alive, to the descriptor of the caller.
    let written = unsafe { libc::write(terminal, bytes.as_ptr().cast(), bytes.len()) };
    if written < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(written as usize)
    }
}

/// The messages tmux writes in its exit line, between `[` and `]` (checked against the strings of tmux 3.6b and 3.8).
const EXIT_MESSAGES: [&str; 8] = [
    "detached",
    "detached and SIGHUP",
    "lost tty",
    "terminated",
    "server exited unexpectedly",
    "exited",
    "server exited",
    "unknown reason",
];

/// The messages that name the session, up to where its name begins: `detached (from session NAME)`.
const EXIT_SESSION_HEADS: [&str; 2] = [
    "[detached (from session ",
    "[detached and SIGHUP (from session ",
];

/// Whether `part`, which starts with a `[`, is tmux's exit line (`[`, one of its messages, `]` and a newline, the
/// newline not yet there or not) or the start of one cut short. A session's name is anything with no newline, and
/// tmux cuts the message at 255 bytes, so a session form may end without its `)`.
fn could_be_exit_line(part: &[u8]) -> bool {
    if part.len() > EXIT_LINE_BYTES {
        return false;
    }
    for message in EXIT_MESSAGES {
        if format!("[{message}]\n").as_bytes().starts_with(part) {
            return true;
        }
    }
    for head in EXIT_SESSION_HEADS {
        if head.as_bytes().starts_with(part) {
            return true;
        }
        let Some(rest) = part.strip_prefix(head.as_bytes()) else {
            continue;
        };
        // With no newline the name is still being written or the line is finished and waits for its newline; with
        // one, it is the last byte and follows the `]`.
        let name = match rest.iter().position(|&b| b == b'\n') {
            None => return true,
            Some(at) if at + 1 == rest.len() => &rest[..at],
            Some(_) => continue,
        };
        if name.ends_with(b"]") {
            return true;
        }
    }
    false
}

/// Where the part that waits begins in `data`, or `data.len()` when none waits: the earliest `[` in the last line
/// (the text after the last newline but the final one) from which the end of `data` is tmux's exit line or the start
/// of one cut short ([`could_be_exit_line`]), at most [`EXIT_LINE_BYTES`] long. A `[` right after an ESC byte
/// (`before` is the byte before `data`, when one was queued) belongs to an escape sequence and never starts it. What
/// came before the `[` (a marker with no newline, an earlier line) does not matter.
fn exit_line_start(before: Option<u8>, data: &[u8]) -> usize {
    let body = data.strip_suffix(b"\n").unwrap_or(data);
    let line = body.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let from = line.max(data.len().saturating_sub(EXIT_LINE_BYTES));
    for at in from..data.len() {
        if data[at] != b'[' {
            continue;
        }
        let behind = if at == 0 { before } else { Some(data[at - 1]) };
        if behind != Some(0x1b) && could_be_exit_line(&data[at..]) {
            return at;
        }
    }
    data.len()
}

/// The terminal `terminal` opened again by its name, write-only, non-blocking, not as a controlling terminal and
/// closed on exec; `None` when it has no name, or the name does not open the same device.
fn open_by_name(terminal: RawFd) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let mut name = [0 as libc::c_char; 256];
    // SAFETY: `ttyname_r` writes at most the buffer's length, a name ended by a NUL, into a buffer of ours.
    if unsafe { libc::ttyname_r(terminal, name.as_mut_ptr(), name.len()) } != 0 {
        return None;
    }
    // SAFETY: `open` of the NUL-ended name just written.
    let fd = unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_WRONLY | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` was just opened and is owned by nothing else.
    let own = unsafe { OwnedFd::from_raw_fd(fd) };
    let device = |fd: RawFd| {
        // SAFETY: `fstat` of a descriptor that is open, into a `stat` of ours.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        (unsafe { libc::fstat(fd, &mut stat) } == 0).then_some(stat.st_rdev)
    };
    use std::os::fd::AsRawFd;
    (device(terminal).is_some() && device(terminal) == device(own.as_raw_fd())).then_some(own)
}

/// Whether the program that has the terminal is an ssh: an attach that has a machine (`inside`) is, this Mac's
/// own tmux client is not. A tmux client puts the terminal back as it goes, because its server asks it to; an
/// ssh that is ended does not undo what the tmux on the far side set (the alternate screen, the mouse capture),
/// and what that tmux wrote to undo it is lost with the connection.
fn is_remote(inside: &str) -> bool {
    !inside.is_empty()
}

/// How the client the app told to end was left.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum End {
    /// It ended within the wait and is reaped.
    Gone,
    /// An ssh that did not end within the wait was sent `SIGKILL` (reaped within [`KILLED_REAP_WAIT`] or not: it
    /// runs no more code either way).
    Killed,
    /// A tmux client that did not end within the wait, left running.
    Running,
}

/// Whether the app writes the screen's restore bytes after ending the client: for an ssh that is gone or killed.
/// Never over a client that may still be running, which would draw them beside what it writes.
fn puts_away_after(remote: bool, end: End) -> bool {
    remote && end != End::Running
}

/// Whether the app puts the terminal's modes back after ending the client: only for an ssh it killed. One that ended
/// by itself undid the raw modes it had set as it went.
fn puts_modes_back_after(remote: bool, end: End) -> bool {
    remote && end == End::Killed
}

/// Sets the modes `saved` on the terminal `fd` at once. `fd` is standard input in the app; a test aims it at a pty.
fn put_back_modes(fd: libc::c_int, saved: &libc::termios) {
    // SAFETY: `tcsetattr` of a descriptor number with a `termios` that is alive; a failure is all there is.
    unsafe {
        libc::tcsetattr(fd, libc::TCSANOW, saved);
    }
}

/// Ends the client `pid` that has the terminal ([`end_the_client`]) and, for an ssh that is gone or killed, puts
/// the terminal away ([`put_the_terminal_away`] with the screen's own restore bytes, one `write(2)`), and for one
/// it killed puts the cooked modes of [`super::found_modes`] back (the ssh set the terminal raw and died before it
/// could undo that; crossterm's own raw mode is off already, so [`put_the_terminal_away`]'s does nothing here).
/// The watchdog writes nothing while the screen is lent, and its grace covers this whole sequence ([`GRACE`]), so
/// only a main thread that is stuck while an ssh has the terminal is left unhandled: the ssh ends with its terminal,
/// and the far tmux's mode stays.
fn end_and_put_away(pid: libc::pid_t, signal: libc::c_int, remote: bool) {
    let end = end_the_client(pid, signal, remote);
    if puts_away_after(remote, end) {
        put_the_terminal_away(&super::restore_sequence(), super::found_modes().as_ref());
    }
    if puts_modes_back_after(remote, end)
        && let Some(saved) = super::found_modes()
    {
        put_back_modes(0, &saved);
    }
}

/// Passes `signal` to the client `pid` (a tmux client detaches cleanly on `SIGTERM` and `SIGHUP`) and waits for it,
/// reaping it, for about [`CLIENT_END_WAIT`]. A client that is stopped is set going, since a signal waits for it.
/// Answers how it was left. An ssh (`remote`) that is still there after the wait gets `SIGKILL` and a reap
/// bounded by [`KILLED_REAP_WAIT`] (so a remote client is `Gone` or `Killed`, never `Running`); a tmux client that
/// is not gone is left as it is.
fn end_the_client(pid: libc::pid_t, signal: libc::c_int, remote: bool) -> End {
    // SAFETY: `kill` of the client this process started and has not reaped.
    unsafe {
        libc::kill(pid, signal);
        libc::kill(pid, libc::SIGCONT);
    }
    if reaped_within(pid, CLIENT_END_WAIT) {
        return End::Gone;
    }
    if !remote {
        return End::Running;
    }
    // SAFETY: as above: the client was not reaped, so its pid is still this process's child.
    unsafe { libc::kill(pid, libc::SIGKILL) };
    reaped_within(pid, KILLED_REAP_WAIT);
    End::Killed
}

/// How often the guard of a client looks, and how long it gives a client it has hung up to end before `SIGKILL`.
const GUARD_LOOK_MS: libc::c_long = 100;
const GUARD_WAIT_LOOKS: u32 = 8;

/// A process the app forks while a client (a tmux client of this Mac, or the ssh of a machine's) has the terminal,
/// so that the client ends with the app however the app ends. The app's own wait ends the client when the app is
/// told to end or its supervisor goes ([`Feed::wait_for`]); an app that is killed (`SIGKILL`, the out-of-memory
/// killer) runs nothing, and the client, which is not in a group anything ends, would stay on the terminal beside
/// the shell that has it back. The guard looks every [`GUARD_LOOK_MS`] whether the app and its supervisor are both
/// gone: an app that is gone while its supervisor lives leaves the client where it is, on purpose (the supervisor
/// waits for it and starts the list again once it ends). Then it hangs the client up, kills it if it is still there
/// after [`GUARD_WAIT_LOOKS`] looks, for an ssh puts the terminal away as the app's own end does, and puts the modes
/// the terminal had when the app started back once the client is gone (a tmux client puts back the lent ones, with no
/// echo, as it ends; an ssh that was killed leaves raw ones). It ends by
/// itself when the client is gone, and the app ends it (and reaps it) when the attach is over. It touches the one
/// pid it was given, never a name.
struct ClientGuard {
    pid: libc::pid_t,
}

/// Sleeps `ms` milliseconds without allocating or taking a lock (the guard runs in a forked copy of a process with
/// threads, so it may call only what is async-signal-safe).
fn guard_nap(ms: libc::c_long) {
    let nap = libc::timespec {
        tv_sec: 0,
        tv_nsec: ms * 1_000_000,
    };
    // SAFETY: `nanosleep` of a timespec that is alive; an interrupted sleep only ends early.
    unsafe { libc::nanosleep(&nap, std::ptr::null_mut()) };
}

impl ClientGuard {
    /// Forks the guard of `client`, a child of this process. `None` when the fork fails: the attach then runs as
    /// it did, with only the app's own wait to end it.
    fn start(client: libc::pid_t, supervisor: libc::pid_t, remote: bool) -> Option<ClientGuard> {
        // Everything the guard needs is made here: the child of a fork may not allocate or lock.
        let away = if remote {
            super::restore_sequence()
        } else {
            Vec::new()
        };
        // For a tmux client of this Mac too: it puts back the lent modes, with no echo, as it ends.
        let cooked = super::found_modes();
        // SAFETY: `getpid` takes nothing and cannot fail; `tcgetpgrp` of a descriptor number (-1 for no terminal).
        let (app, foreground) = unsafe { (libc::getpid(), libc::tcgetpgrp(0)) };
        // SAFETY: the child of this fork calls only async-signal-safe functions (`guard_run`) and ends with
        // `_exit`; it never returns into this process's code.
        match unsafe { libc::fork() } {
            -1 => None,
            0 => guard_run(app, supervisor, client, &away, cooked.as_ref(), foreground),
            pid => Some(ClientGuard { pid }),
        }
    }
}

impl Drop for ClientGuard {
    /// The attach is over: the guard is ended and reaped (it only sleeps and looks, so `SIGKILL` loses nothing).
    fn drop(&mut self) {
        // SAFETY: `kill` and `waitpid` of the child this process forked and has not reaped.
        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
            let mut status: libc::c_int = 0;
            loop {
                let waited = libc::waitpid(self.pid, &mut status, 0);
                if waited >= 0
                    || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                {
                    break;
                }
            }
        }
    }
}

/// The body of the guard of `client` for the app `app` under `supervisor`: only async-signal-safe calls, no allocation. `away` is what
/// puts the screen away (empty for a client of this Mac's own tmux, which does it itself) and `cooked` the modes the
/// terminal had when the app started, put back once the client is gone (it ended on the hang-up, or was killed), and
/// only while the terminal's foreground process group is still `foreground`, the one it had at the attach: a shell
/// that has taken the terminal back has set its own modes (a line editor's), which are not put into cooked mode under it.
fn guard_run(
    app: libc::pid_t,
    supervisor: libc::pid_t,
    client: libc::pid_t,
    away: &[u8],
    cooked: Option<&libc::termios>,
    foreground: libc::pid_t,
) -> ! {
    // SAFETY: every call below is async-signal-safe and takes only values or buffers that are alive.
    unsafe {
        // A guard that is stopped for writing to a terminal that is another group's now would never end.
        libc::signal(libc::SIGTTOU, libc::SIG_IGN);
        libc::signal(libc::SIGTTIN, libc::SIG_IGN);
        // What the app holds (a lock, the pipes of the connections) is not the guard's to keep alive.
        for fd in 3..1024 {
            libc::close(fd);
        }
        loop {
            if libc::kill(client, 0) != 0 {
                libc::_exit(0);
            }
            // Both gone: the app (this guard's parent changed) and the supervisor (no process, or init's pid).
            if libc::getppid() != app && (supervisor <= 1 || libc::kill(supervisor, 0) != 0) {
                break;
            }
            guard_nap(GUARD_LOOK_MS);
        }
        libc::kill(client, libc::SIGHUP);
        libc::kill(client, libc::SIGCONT);
        for look in 0..=GUARD_WAIT_LOOKS {
            guard_nap(GUARD_LOOK_MS);
            if libc::kill(client, 0) != 0 {
                break;
            }
            if look == GUARD_WAIT_LOOKS {
                libc::kill(client, libc::SIGKILL);
                guard_nap(GUARD_LOOK_MS);
            }
        }
        if !away.is_empty() && libc::isatty(1) == 1 {
            libc::write(1, away.as_ptr().cast(), away.len());
        }
        if let Some(saved) = cooked
            && foreground > 0
            && libc::tcgetpgrp(0) == foreground
        {
            libc::tcsetattr(0, libc::TCSANOW, saved);
        }
        libc::_exit(0)
    }
}

/// Whether the child `pid` is gone, reaping it, within about `wait`. An interrupted `waitpid` is asked again (it
/// says nothing of the child); `ECHILD` means the child is not this process's to wait for, which counts as gone.
fn reaped_within(pid: libc::pid_t, wait: Duration) -> bool {
    let until = Instant::now() + wait;
    loop {
        let mut status: libc::c_int = 0;
        // SAFETY: `waitpid` of that client, with a status of its own to write to.
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if waited < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if waited != 0 {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The check that the app was told to end while a client had the terminal: a signal came, or its supervisor is
/// gone. When it holds, the screen is not taken back (`lend_through`).
fn ending(supervisor: libc::pid_t) -> impl FnOnce() -> bool {
    // SAFETY (in the closure): `getppid` takes nothing and cannot fail.
    move || signalled() || gone_from(supervisor, unsafe { libc::getppid() })
}

/// What the app says when it is back from an attach: why the attach ended badly, when it did, with the
/// popup's note for the landing (a name that had to change, `created worktree X`) in front of it, as the popup's
/// failed switch says it: `note (reason)`. An attach that went in says nothing of getting there: the note was
/// about going in, and the person has been in the session since, as the popup says nothing once it switched.
fn back_words(note: Option<&str>, failure: Option<&str>) -> Option<String> {
    match (note, failure) {
        (Some(note), Some(why)) => Some(format!("{note} ({why})")),
        (None, Some(words)) => Some(words.to_string()),
        (_, None) => None,
    }
}

/// How often the wait for an attach lets the machines move on.
const WAIT_LOOK: Duration = Duration::from_millis(150);

/// How long the wait for a client sleeps between two looks for it once its standard output has hung up with nothing
/// in it (see [`ClientOutput::put_through_within`]): a few milliseconds, so that the end of a client that closed its
/// output and ended is noticed at once.
const HANGUP_STEP: Duration = Duration::from_millis(5);

/// How long the wait for a client sleeps after a look at its hung-up output that found nothing, when the hang-up is
/// `age` old and a look is `wait`: [`HANGUP_STEP`] while the hang-up is younger than one look ([`WAIT_LOOK`]), the
/// whole `wait` after that.
fn hung_up_nap(age: Duration, wait: Duration) -> Duration {
    if age < WAIT_LOOK {
        wait.min(HANGUP_STEP)
    } else {
        wait
    }
}

/// How long the app waits, after its client ended, for the line the key back writes.
const LEFT_WAIT: Duration = Duration::from_millis(500);

/// The words of the loading frame for a go to `id`: a session id (`$3`, `studio:$3`), a pane id (`%7`) or `=name`.
/// The name is the one the session's row shows ([`tree::session_name`]); a session the list does not have (one that
/// is being made) is called by its name when the id is one, else the words are `loading` alone.
fn going_words(snap: &Snapshot, id: &str) -> String {
    if let Some(name) = id.strip_prefix('=') {
        let shown = snap
            .spaces
            .iter()
            .find(|space| space.machine.is_none() && space.session_name == name)
            .map(|space| tree::session_name(snap, &space.session_id))
            .unwrap_or_else(|| name.to_string());
        return view::loading_session(&shown);
    }
    let session = snap
        .panes
        .iter()
        .find(|pane| pane.pane_id == id)
        .map_or(id, |pane| pane.session_id.as_str());
    match tree::session_name(snap, session) {
        name if !name.is_empty() => view::loading_session(&name),
        _ => view::LOADING.to_string(),
    }
}

/// [`going_words`] for the landing `action`, before it is made: the session of a jump or a switch, the session
/// of a pane; a project or a worktree that may not be a session yet, and the next stop, say `loading` alone.
fn landing_words(snap: &Snapshot, action: &actions::Action) -> String {
    match action {
        actions::Action::Jump { session, .. } | actions::Action::SwitchWorkspace { session } => {
            going_words(snap, session)
        }
        _ => view::LOADING.to_string(),
    }
}

#[cfg(test)]
thread_local! {
    /// How many times a wait for a `left` line slept, on this thread: the tests count waits, never time them.
    static LEFT_SLEEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Sleeps one step of a wait for a `left` line, and counts it for the tests.
fn left_step() {
    #[cfg(test)]
    LEFT_SLEEPS.with(|n| n.set(n.get() + 1));
    std::thread::sleep(Duration::from_millis(20));
}

/// The first `left` line addressed to `holder` that is in the events file by `wait` from now, or `None` when
/// none came. Looks at once, so a line that is already there costs nothing.
fn left_line(tail: &mut files::EventTail, holder: &str, wait: Duration) -> Option<Left> {
    let until = Instant::now() + wait;
    loop {
        for line in tail.read_new() {
            if let Down::Left(left) = line
                && left.holder == holder
            {
                return Some(left);
            }
        }
        if Instant::now() >= until {
            return None;
        }
        left_step();
    }
}

/// The terminal this process is on, as `ttyname` gives it (`/dev/ttys004`), or empty.
fn own_tty() -> String {
    // SAFETY: `ttyname` takes a descriptor and returns a pointer into static storage or null; the
    // string is copied before anything else can call it.
    unsafe {
        let name = libc::ttyname(0);
        if name.is_null() {
            String::new()
        } else {
            std::ffi::CStr::from_ptr(name)
                .to_string_lossy()
                .into_owned()
        }
    }
}

/// Whether an action is a landing: it goes somewhere a client is switched to, which the app has none
/// of. The doorway into a machine's new session (`new`, the row of a machine with no session) is one: the app
/// goes in at once.
fn lands(action: &actions::Action) -> bool {
    use actions::Action::{
        Doorway, Jump, NewWorktree, NextUp, OpenProject, OpenWorktree, SwitchWorkspace,
    };
    matches!(
        action,
        Jump { .. }
            | SwitchWorkspace { .. }
            | OpenProject { .. }
            | OpenWorktree { .. }
            | NewWorktree { .. }
            | NextUp { .. }
    ) || matches!(action, Doorway { id, .. } if id == crate::machine::words::NEW_ID)
}

/// `local` with every machine of `views` merged in: the rows and the closed worktrees, as the screen
/// is given them, both at `now_ms`.
fn combine(local: &Local, views: &[MachineView], now_ms: u64) -> (Snapshot, Vec<WorktreeRecord>) {
    (
        machines::merge(local.snap.clone(), views, now_ms),
        machines::merge_worktrees(local.worktrees.clone(), views),
    )
}

/// A snapshot as the app shows it: no row is marked as the session of a client or the one before it.
fn for_app(mut snap: Snapshot) -> Snapshot {
    snap.own_pane = None;
    snap.current_session = None;
    snap.previous_session = None;
    snap
}

/// The first words of the app when there are two doubts: the failure to go to `last`, then the `[machines]`
/// doubt, joined with `; `, so that neither takes the other's place; with one, that one; with none, none.
fn first_words(failure: Option<String>, doubt: Option<String>) -> Option<String> {
    match (failure, doubt) {
        (Some(failure), Some(doubt)) => Some(format!("{failure}; {doubt}")),
        (one, None) | (None, one) => one,
    }
}

/// The active pane of the session attached most lately (`session_last_attached`), among the sessions
/// of `snap` that have a pane to be on; `None` when none was ever attached.
fn last_session_pane(sessions: &[SessionInfo], snap: &Snapshot) -> Option<String> {
    most_lately_attached(sessions.iter().filter(|s| {
        s.session_last_attached > 0
            && snap
                .spaces
                .iter()
                .any(|space| space.machine.is_none() && space.session_id == s.session_id)
    }))
    .and_then(|s| {
        snap.spaces
            .iter()
            .find(|space| space.machine.is_none() && space.session_id == s.session_id)
            .and_then(|space| space.active_pane_id.clone())
    })
}

/// The session of `sessions` attached most lately: the greatest `session_last_attached`, and among equals the
/// FIRST one listed (a server whose sessions were never attached has all of them at 0). Each caller says
/// which sessions count before it asks, so that the cursor and `--go last` choose by the one rule.
fn most_lately_attached<'a>(
    sessions: impl Iterator<Item = &'a SessionInfo>,
) -> Option<&'a SessionInfo> {
    let mut best: Option<&SessionInfo> = None;
    for session in sessions {
        if best.is_none_or(|b| session.session_last_attached > b.session_last_attached) {
            best = Some(session);
        }
    }
    best
}

/// What `--go last` goes to: the session of this Mac attached most lately, and with no tmux server (or none
/// with a session) the session `taw open .` makes for the app's current directory, by [`crate::cli::open::open`]
/// itself (its hooks, its naming), asked for its envelope so that the session it made is named and not parsed
/// out of a command line. The words are those of the failure, for a toast.
fn last_target(
    tmux: &Tmux,
    cfg: &Config,
    paths: &Paths,
    taw_bin: &Path,
) -> Result<GoTarget, String> {
    last_of(tmux.list_sessions(), || {
        let ctx = crate::cli::Ctx {
            tmux: tmux.clone(),
            cfg: cfg.clone(),
            paths: paths.clone(),
            taw_bin: taw_bin.to_path_buf(),
        };
        let here = crate::cli::open::Surroundings::from_env().map_err(|e| format!("{e:#}"))?;
        match crate::cli::open::open(&ctx, &[".".to_string()], true, &here) {
            Ok(crate::cli::open::Done::Envelope(envelope)) => envelope["session"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| "taw open did not name the session it made".to_string()),
            Ok(_) => Err("taw open did not name the session it made".to_string()),
            Err(e) => Err(format!("{e:#}")),
        }
    })
}

/// [`pick_last`] over a listing of the sessions as tmux gave it: "no server running" is no session (the open
/// makes one), and any other failure of the listing is its words, with `make` never called, so that a listing
/// that failed for a passing reason cannot lead to an open while sessions exist.
fn last_of(
    listing: anyhow::Result<Vec<SessionInfo>>,
    make: impl FnOnce() -> Result<String, String>,
) -> Result<GoTarget, String> {
    let sessions = match listing {
        Ok(sessions) => sessions,
        Err(e) if crate::tmux::no_server(&e) => Vec::new(),
        Err(e) => return Err(format!("{e:#}")),
    };
    pick_last(&sessions, make)
}

/// The session of `sessions` with the greatest `session_last_attached`, the first one listed among equals (a
/// server whose sessions were never attached has all of them at 0), as [`GoTarget::Session`] by its id; with no
/// session, the name `make` gives to the one it makes, as `=name`.
fn pick_last(
    sessions: &[SessionInfo],
    make: impl FnOnce() -> Result<String, String>,
) -> Result<GoTarget, String> {
    match most_lately_attached(sessions.iter()) {
        Some(session) => Ok(GoTarget::Session(session.session_id.clone())),
        None => make().map(|name| GoTarget::Session(format!("={name}"))),
    }
}

/// The app's record file. It is removed by [`Record::remove`] and by nothing else: dropped by a panic or an
/// error it stays, and the supervisor, which reads it after a crash, removes it.
struct Record {
    paths: Paths,
    record: AppRecord,
}

impl Record {
    fn write(paths: &Paths) -> Record {
        let record = AppRecord {
            pid: std::process::id(),
            // SAFETY: `getppid` takes nothing and cannot fail.
            supervisor: unsafe { libc::getppid() }.max(0) as u32,
            holder: conn::holder_word(),
            started_at: files::now_ms(),
            ..AppRecord::default()
        };
        files::write_app_record(paths, &record);
        Record {
            paths: paths.clone(),
            record,
        }
    }

    /// The supervisor the record names.
    fn supervisor(&self) -> libc::pid_t {
        self.record.supervisor as libc::pid_t
    }

    /// Whether the supervisor named by the record is no longer this process's parent.
    fn orphaned(&self) -> bool {
        // SAFETY: `getppid` takes nothing and cannot fail.
        let now = unsafe { libc::getppid() };
        gone_from(self.record.supervisor as libc::pid_t, now)
    }

    /// The lease holder this app is.
    fn holder(&self) -> &str {
        &self.record.holder
    }

    /// The client the app waits for: its process, the terminal it runs on, and the machine it is inside
    /// (`""` for a client of this Mac).
    fn attached(&mut self, client_pid: u32, tty: &str, inside: &str) {
        self.record.client_pid = client_pid;
        self.record.client_tty = tty.to_string();
        self.record.inside = inside.to_string();
        files::write_app_record(&self.paths, &self.record);
    }

    /// The client is gone, and so is the machine it was inside.
    fn detached(&mut self) {
        self.attached(0, "", "");
    }

    /// The app has ended as it was asked to: its record goes.
    fn remove(&self) {
        files::remove_app_record(&self.paths, self.record.pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::wire::{State, WireSpace, WireWorktree};
    use crate::tui::fixtures::{snapshot, worktrees};

    /// An attach through the session the person came from is made again, plain, only when it failed because that
    /// session closed (it is gone now), the app is not ending, and the target is still there. A hang-up or a TERM
    /// ends a client the same way (exit 1, a session still there), and no second attach is made on a closed
    /// terminal.
    #[test]
    fn a_failed_attach_through_a_came_from_is_made_again_only_when_the_came_from_closed() {
        use std::os::unix::process::ExitStatusExt;
        let failed: Result<std::process::ExitStatus, String> =
            Ok(std::process::ExitStatus::from_raw(1 << 8));
        let well: Result<std::process::ExitStatus, String> =
            Ok(std::process::ExitStatus::from_raw(0));
        let never =
            || -> bool { panic!("asked about a session before every earlier condition held") };
        assert!(
            attach_again_plain(true, &failed, false, || true, || true),
            "failed, came-from gone, target there"
        );
        assert!(
            !attach_again_plain(true, &failed, false, || true, || false),
            "failed, came-from gone, target gone"
        );
        assert!(
            !attach_again_plain(true, &failed, false, || false, never),
            "failed, but the came-from is still there: a hang-up or a TERM, not a closed session"
        );
        assert!(
            !attach_again_plain(true, &failed, true, never, never),
            "failed while the app is ending (a signal or a gone supervisor)"
        );
        assert!(
            !attach_again_plain(false, &failed, false, never, never),
            "a plain attach is not made again"
        );
        assert!(
            !attach_again_plain(true, &well, false, never, never),
            "a client that ended well"
        );
        assert!(
            !attach_again_plain(true, &Err("could not attach".into()), false, never, never),
            "not started"
        );
    }

    /// A gone terminal ends the app as a signal and a gone supervisor do: the decision to attach again then says no
    /// even when the came-from is gone and the target is there.
    #[test]
    fn a_gone_terminal_means_the_app_is_ending_and_no_second_attach() {
        use std::os::unix::process::ExitStatusExt;
        assert!(!is_ending(false, false, true), "all well");
        assert!(is_ending(true, false, true), "signalled");
        assert!(is_ending(false, true, true), "supervisor gone");
        assert!(is_ending(false, false, false), "terminal gone");
        let failed: Result<std::process::ExitStatus, String> =
            Ok(std::process::ExitStatus::from_raw(1 << 8));
        assert!(
            !attach_again_plain(
                true,
                &failed,
                is_ending(false, false, false),
                || true,
                || true
            ),
            "failed, came-from gone, target there, terminal gone: no retry"
        );
        assert!(
            attach_again_plain(
                true,
                &failed,
                is_ending(false, false, true),
                || true,
                || true
            ),
            "the same on a live terminal retries"
        );
    }

    fn session(id: &str, last_attached: u64) -> SessionInfo {
        SessionInfo {
            session_id: id.to_string(),
            session_name: id.to_string(),
            session_path: "/".to_string(),
            session_attached: 0,
            session_windows: 1,
            session_group_size: 0,
            active_window_id: "@1".to_string(),
            session_last_attached: last_attached,
        }
    }

    #[test]
    fn a_tick_merges_the_rows_and_the_worktrees_of_every_machine() {
        let local = Local {
            snap: snapshot(),
            sessions: Vec::new(),
            worktrees: worktrees(),
        };
        let mut moved = worktrees().remove(0);
        moved.workspace_id = "w9".to_string();
        let state = State {
            spaces: vec![WireSpace {
                session_id: "$3".into(),
                session_name: "garden".into(),
                ..WireSpace::default()
            }],
            worktrees: vec![WireWorktree::from(&moved)],
            ..State::default()
        };
        let views = [MachineView {
            name: "pi".to_string(),
            live: true,
            state: Some(state),
            ..MachineView::default()
        }];

        let (snap, records) = combine(&local, &views, 1_000);
        assert_eq!(snap.machines.len(), 1, "the header of pi");
        assert_eq!(
            snap.spaces.len(),
            local.snap.spaces.len() + 1,
            "its session"
        );
        assert_eq!(records.len(), 2, "this Mac's worktree and pi's");
        assert_eq!(records[1].workspace_id, "pi:w9");
        assert_eq!(records[1].machine, Some(0));

        // With no machines the merge changes nothing: no header, no row, no record.
        let (snap, records) = combine(&local, &[], 1_000);
        assert!(snap.machines.is_empty());
        assert_eq!(snap.spaces.len(), local.snap.spaces.len());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].workspace_id, "w6");
    }

    #[test]
    fn the_app_marks_no_row_as_a_client_session() {
        let mut snap = snapshot();
        snap.current_session = Some("$1".into());
        snap.previous_session = Some("$2".into());
        assert!(snap.own_pane.is_some());
        let snap = for_app(snap);
        assert_eq!(snap.own_pane, None);
        assert_eq!(snap.current_session, None);
        assert_eq!(snap.previous_session, None);
        assert!(!snap.spaces.is_empty(), "and only that is taken off");
    }

    #[test]
    fn the_cursor_opens_on_the_session_attached_most_lately() {
        let snap = snapshot();
        let sessions = [session("$2", 100), session("$4", 300), session("$1", 200)];
        assert_eq!(last_session_pane(&sessions, &snap).as_deref(), Some("%411"));
        // Never attached is no last session; a session the snapshot does not have is not one either.
        let sessions = [session("$2", 0), session("$99", 500)];
        assert_eq!(last_session_pane(&sessions, &snap), None);
        assert_eq!(last_session_pane(&[], &snap), None);
    }

    /// Two sessions attached in the same second: the cursor opens on the first listed and `--go last` goes
    /// into the first listed, by the one rule of [`most_lately_attached`].
    #[test]
    fn two_sessions_attached_in_the_same_second_are_chosen_by_the_first_listed_by_both_callers() {
        let snap = snapshot();
        let sessions = [session("$2", 300), session("$4", 300), session("$1", 100)];
        assert_eq!(last_session_pane(&sessions, &snap).as_deref(), Some("%211"));
        let sessions = [session("$4", 300), session("$2", 300)];
        assert_eq!(last_session_pane(&sessions, &snap).as_deref(), Some("%411"));
        let never = || -> Result<String, String> { panic!("a session exists") };
        assert_eq!(
            pick_last(&[session("$2", 300), session("$4", 300)], never),
            Ok(GoTarget::Session("$2".into()))
        );
        assert_eq!(
            pick_last(&[session("$4", 300), session("$2", 300)], never),
            Ok(GoTarget::Session("$4".into()))
        );
    }

    #[test]
    fn the_landings_are_the_actions_that_would_switch_a_client() {
        use actions::Action;
        let landing = [
            Action::Jump {
                session: "$1".into(),
                window: "@1".into(),
                pane: "%1".into(),
            },
            Action::SwitchWorkspace {
                session: "$1".into(),
            },
            Action::OpenProject { path: "~/a".into() },
            Action::OpenWorktree {
                workspace: "w1".into(),
            },
            Action::NewWorktree {
                workspace: "w1".into(),
                branch: "b".into(),
            },
            Action::NextUp { own: None },
        ];
        for action in &landing {
            assert!(lands(action), "{action:?}");
        }
        let stays = [
            Action::KillPane { pane: "%1".into() },
            Action::RenameWorkspace {
                session: "$1".into(),
                name: "x".into(),
            },
            Action::KillWorkspace {
                session: "$1".into(),
            },
        ];
        for action in &stays {
            assert!(!lands(action), "{action:?}");
        }
    }
    /// The watchdog writes the screen's restore bytes only when the terminal is there and the screen is not lent.
    #[test]
    fn the_watchdog_writes_only_to_a_terminal_that_is_there_and_not_lent() {
        assert!(puts_away(false, true), "free and there");
        assert!(!puts_away(true, true), "lent");
        assert!(!puts_away(false, false), "gone");
        assert!(!puts_away(true, false), "lent and gone");
    }

    /// The watchdog's decision: a gone terminal ends the process at once, a gone supervisor or a passed on
    /// signal give the loop its grace, and with all fine nothing is done.
    #[test]
    fn the_watchdog_ends_for_a_gone_terminal_a_gone_supervisor_and_a_passed_on_signal() {
        assert_eq!(judge(500, 500, true, false), Watch::Fine);
        assert_eq!(judge(500, 1, true, false), Watch::EndSoon, "orphaned");
        assert_eq!(judge(500, 500, true, true), Watch::EndSoon, "signalled");
        assert_eq!(judge(500, 500, false, false), Watch::EndNow, "terminal");
        assert_eq!(judge(500, 1, false, true), Watch::EndNow, "terminal first");
        // A supervisor that died before the child first looked leaves both pids at 1: still an orphan.
        assert_eq!(judge(1, 1, true, false), Watch::EndSoon, "started under 1");
        assert!(gone_from(1, 1));
        assert!(!gone_from(500, 500));
    }

    // Only the BSDs and macOS have `revoke(2)`; neither glibc nor musl does.
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    unsafe extern "C" {
        /// `revoke(2)`: every open descriptor of the device at `path` is hung up, as a closed window does.
        fn revoke(path: *const libc::c_char) -> libc::c_int;
    }

    /// Keeps `fds` from the processes other tests start meanwhile: `openpty` makes them inheritable, and a stand-in
    /// that a parallel test runs would hold the master open until it ended, so a master that was closed would
    /// not hang the slave up yet.
    fn close_on_exec(fds: &[libc::c_int]) {
        for fd in fds {
            // SAFETY: `fcntl` of descriptors this test made and still holds.
            unsafe { libc::fcntl(*fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
    }

    /// A terminal is there until it is revoked, which is how a hung-up pane's tty is left to the process on it
    /// (`lsof` shows `(revoked)`); a descriptor that is no terminal is none either.
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    #[test]
    fn a_revoked_terminal_is_not_there_any_more() {
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: `openpty` writes the two descriptors; the nulls are its defaults.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(opened, 0, "no pseudo terminal");
        close_on_exec(&[master, slave]);
        assert!(terminal_is_there(slave), "a live terminal is there");
        // SAFETY: `ttyname` of the descriptor just made, copied at once; `revoke` of that device.
        unsafe {
            let device = std::ffi::CStr::from_ptr(libc::ttyname(slave)).to_owned();
            assert_eq!(revoke(device.as_ptr()), 0, "revoke failed");
        }
        assert!(!terminal_is_there(slave), "a revoked one is gone");
        // SAFETY: closing the two descriptors made here.
        unsafe {
            libc::close(slave);
            libc::close(master);
        }
        let null = std::fs::File::open("/dev/null").unwrap();
        assert!(!terminal_is_there(std::os::fd::AsRawFd::as_raw_fd(&null)));
    }

    /// A terminal whose master closed with no revoke is gone too: on macOS `isatty` still says yes of it, and
    /// its reads come back with nothing for ever, so only the hangup it polls with tells. One with input
    /// waiting is not gone.
    #[test]
    fn a_terminal_whose_master_closed_is_not_there_any_more() {
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: `openpty` writes the two descriptors; the nulls are its defaults.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(opened, 0, "no pseudo terminal");
        close_on_exec(&[master, slave]);
        assert!(terminal_is_there(slave), "a live terminal is there");
        // Input waiting is not a hangup.
        // SAFETY: `write` of a buffer that is alive, to the master just made.
        unsafe { libc::write(master, b"hi\n".as_ptr().cast(), 3) };
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            terminal_is_there(slave),
            "input is waiting, the master is open"
        );
        // SAFETY: closing the master made here.
        unsafe { libc::close(master) };
        // On Linux the pty driver hangs the slave up as the master closes, so `isatty` is 0 there already.
        #[cfg(target_os = "macos")]
        assert!(
            // SAFETY: `isatty` of the slave, which is still open.
            unsafe { libc::isatty(slave) } == 1,
            "isatty alone still says yes"
        );
        // A process another test starts meanwhile holds a copy of the master for the moments between its fork and
        // its exec, so the hangup is waited for, and not asserted at one instant.
        let until = Instant::now() + Duration::from_secs(20);
        while terminal_is_there(slave) {
            assert!(
                Instant::now() < until,
                "a master that closed is not gone after 20 s; processes of the tests:\n{}",
                String::from_utf8_lossy(
                    &std::process::Command::new("/bin/ps")
                        .args(["-Ao", "pid=,ppid=,stat=,args="])
                        .output()
                        .map(|out| out.stdout)
                        .unwrap_or_default()
                )
                .lines()
                .filter(|line| line.contains("taw"))
                .collect::<Vec<_>>()
                .join("\n")
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        // SAFETY: closing the slave made here.
        unsafe { libc::close(slave) };
    }

    /// A feed over `tmux` with no machines (no connection is ever made) and a record of its own.
    pub(super) fn feed_over<'a>(tmux: &'a Tmux, cfg: &'a Config, paths: &'a Paths) -> Feed<'a> {
        Feed {
            tmux,
            cfg,
            paths,
            git: data::GitWorker::new(GIT_TTL),
            hub: Machines::start(conn_ctx(paths, ""), Vec::new()),
            machines: Vec::new(),
            config_watch: ConfigWatch::new(stamp_of(paths)),
            doubted: None,
            server: String::new(),
            ssh: Ssh {
                bin: "/nonexistent/ssh".into(),
            },
            local: Local::default(),
            lefts: Vec::new(),
            entering: None,
            walk_said: None,
            toasts: toasts::Toaster::new(paths, Path::new("/nonexistent/taw")),
            remote_preview: remote_preview::RemotePreview::default(),
            remote: remote_actions::Rows::default(),
            pasting: crate::tui::pasting::Pasting::default(),
            record: Record::write(paths),
            own_pane: None,
            last_attached: None,
            before_attached: None,
        }
    }

    /// The popup key of this build says the session the client was in and the client's own last session: the app
    /// keeps both for the next attach and asks tmux nothing. A key back of a taw from before those names the pane only:
    /// the app asks tmux the pane's session (one call) and takes the session it attached as the one before it.
    #[test]
    fn where_the_popup_key_left_the_client_comes_from_its_line_or_from_tmux_for_an_older_key_back()
    {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        use crate::machine::wire::Left;
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let kept = |feed: &Feed| {
            (
                feed.last_attached.clone().unwrap_or_default(),
                feed.before_attached.clone().unwrap_or_default(),
            )
        };
        let asked = calls(&log).len();
        let line = |session: &str, last: &str| Left {
            pane: "%5".into(),
            session: Some(session.into()),
            last: Some(last.into()),
            ..Left::default()
        };
        feed.left_from(Some(&line("$7", "my work")), Some("$1".into()), Some("$0"));
        assert_eq!(
            kept(&feed),
            ("$7".into(), "=my work".into()),
            "moved in tmux"
        );
        feed.left_from(Some(&line("$1", "zed")), Some("$1".into()), Some("$0"));
        assert_eq!(
            kept(&feed),
            ("$1".into(), "=zed".into()),
            "on the target again"
        );
        feed.left_from(Some(&line("$1", "")), Some("$1".into()), Some("$0"));
        assert_eq!(
            kept(&feed),
            ("$1".into(), String::new()),
            "a client with no last session"
        );
        assert_eq!(calls(&log).len(), asked, "{:?}", calls(&log));

        let older = Left {
            pane: "%5".into(),
            ..Left::default()
        };
        feed.left_from(Some(&older), Some("$1".into()), Some("$0"));
        assert_eq!(kept(&feed), ("$3".into(), "$1".into()), "an older key back");
        assert_eq!(calls(&log).len(), asked + 1, "{:?}", calls(&log));
        feed.left_from(None, Some("$1".into()), Some("$0"));
        assert_eq!(kept(&feed), ("$1".into(), "$0".into()), "a plain detach");
    }

    /// With `[theme] auto_switch` on, a tick of the app inside tmux asks for the theme of the client that shows its
    /// own pane, by the pane (a `display-message` at the end of the tick's one call), and the screen it shows
    /// carries the answer, so that the app draws the theme of that mode; outside tmux (no pane) it asks nothing and
    /// keeps `name`.
    #[test]
    fn a_tick_of_the_app_follows_the_theme_of_the_client_showing_its_pane() {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg: Config = toml::from_str(
            "[theme]\nname = \"nord\"\nauto_switch = true\ndark_name = \"dracula\"\nlight_name = \"solarized\"\n",
        )
        .unwrap();
        let theme = theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme;
        let mut app = App::new(&cfg, theme, String::new(), Snapshot::default());
        let mut feed = feed_over(&tmux, &cfg, &paths);
        feed.server = "4211 1790000000".to_string();
        let mut shown = "nord".to_string();

        // Outside tmux: nothing is asked and the name stays.
        feed.tick(&tmux, &mut app);
        super::super::follow_theme(&cfg, &paths, Path::new("taw"), &mut app, &mut shown);
        assert!(
            calls(&log)
                .iter()
                .all(|call| !call.iter().any(|word| word.contains("client_theme"))),
            "{:?}",
            calls(&log)
        );
        assert_eq!(shown, "nord");

        // In a pane: one question about it, in the call that lists, and the dark name is drawn.
        feed.own_pane = Some("%5".to_string());
        feed.tick(&tmux, &mut app);
        super::super::follow_theme(&cfg, &paths, Path::new("taw"), &mut app, &mut shown);
        let asked: Vec<_> = calls(&log)
            .into_iter()
            .filter(|call| call.iter().any(|word| word == "#{client_theme}"))
            .collect();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert_eq!(asked[0][0], "list-panes", "{asked:?}");
        assert_eq!(
            asked[0][asked[0].len() - 5..],
            ["display-message", "-p", "-t", "%5", "#{client_theme}"]
        );
        assert_eq!(app.snap.client_theme.as_deref(), Some("dark"));
        assert_eq!(shown, "dracula");
        assert_eq!(
            app.theme,
            theme::resolve("dracula", &cfg.theme.custom).theme
        );
    }

    /// With `[theme] auto_switch` and a pane of its own, the pane's light or dark question rides in the one call
    /// that reads the list: every tick, and every read after a come-back or an action (`show`), is one process, never
    /// the list and then the theme. The theme read from that call is the one the screen gets.
    #[test]
    fn with_auto_switch_and_an_own_pane_a_tick_is_one_tmux_call() {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg: Config = toml::from_str("[theme]\nauto_switch = true\n").unwrap();
        let mut app = App::new(
            &cfg,
            theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme,
            String::new(),
            Snapshot::default(),
        );
        let mut feed = feed_over(&tmux, &cfg, &paths);
        feed.server = "4211 1790000000".to_string();
        feed.own_pane = Some("%5".to_string());

        feed.tick(&tmux, &mut app);
        let ticked = calls(&log);
        assert_eq!(ticked.len(), 1, "a tick is one tmux call: {ticked:?}");
        assert_eq!(ticked[0][0], "list-panes");
        assert_eq!(app.snap.client_theme.as_deref(), Some("dark"));

        std::fs::write(&log, "").unwrap();
        feed.show(&tmux, &mut app);
        assert_eq!(calls(&log).len(), 1, "a read after a come-back too");
        assert_eq!(app.snap.client_theme.as_deref(), Some("dark"));
    }

    /// With `auto_switch` off, the one call holds no theme question, pane or no pane.
    #[test]
    fn without_auto_switch_the_call_holds_no_theme_question() {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        assert!(!cfg.theme.auto_switch);
        let mut feed = feed_over(&tmux, &cfg, &paths);
        feed.own_pane = Some("%5".to_string());
        feed.read_local();
        let read = calls(&log);
        assert_eq!(read.len(), 1, "{read:?}");
        assert!(
            read[0].iter().all(|word| !word.contains("client_theme")),
            "{read:?}"
        );
        assert_eq!(feed.local.snap.client_theme, None);
    }

    /// The start with `auto_switch` and a pane of its own is the theme question (it is needed to draw the loading
    /// frame in the right theme) and one read, whose call asks the theme again in itself: two processes, not three.
    #[test]
    fn the_start_with_auto_switch_is_the_theme_question_and_one_read() {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg: Config = toml::from_str("[theme]\nauto_switch = true\n").unwrap();
        let theme = theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme;
        let mut feed = feed_over(&tmux, &cfg, &paths);
        feed.own_pane = Some("%5".to_string());
        let (app, Unlent) =
            open_app(&mut feed, &cfg, theme, String::new(), None, || Ok(Unlent)).unwrap();
        let started = calls(&log);
        let verbs: Vec<&str> = started.iter().map(|call| call[0].as_str()).collect();
        assert_eq!(verbs, ["display-message", "list-panes"], "{started:?}");
        assert_eq!(app.snap.client_theme.as_deref(), Some("dark"));
    }

    /// What the machines announce does not pile up: a tick takes the toasts and the attach ends and drops them.
    #[test]
    fn a_tick_takes_what_the_machines_announced() {
        use crate::cli::test_support::{Stub, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, _) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let theme = theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme;
        let mut app = App::new(&cfg, theme, String::new(), Snapshot::default());
        let mut feed = feed_over(&tmux, &cfg, &paths);
        feed.hub.announce(
            0,
            crate::machine::wire::Toast::default(),
            crate::machine::wire::Left::default(),
        );
        assert_eq!(feed.hub.waiting(), (1, 1), "the announcements are there");

        feed.tick(&tmux, &mut app);

        assert_eq!(feed.hub.waiting(), (0, 0));
    }

    /// The paste-image key does not run on the app's thread, on this Mac's row or a machine's: `perform` returns at
    /// once with the paste under way, a second key says so, and the toast of its end comes when it ends.
    #[test]
    fn the_apps_paste_image_key_returns_at_once_and_its_toast_comes_when_the_paste_ends() {
        use crate::cli::test_support::{Stub, stub_tmux};
        use crate::tui::pasting;
        let dir = tempfile::tempdir().unwrap();
        let (tmux, _) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let theme = theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme;
        let mut app = App::new(&cfg, theme, String::new(), Snapshot::default());
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let (open, gate) = std::sync::mpsc::channel();
        feed.pasting =
            pasting::Pasting::with(pasting::gated(gate, "image pasted into %16 on studio"));
        let action = actions::Action::PasteImage {
            pane: "studio:%16".to_string(),
        };

        let began = Instant::now();
        feed.perform(
            Path::new("/nonexistent/taw"),
            &mut app,
            &mut Unlent,
            &action,
        )
        .unwrap();
        assert!(
            began.elapsed() < Duration::from_secs(3),
            "perform waited for the paste: {:?}",
            began.elapsed()
        );
        assert_eq!(
            app.live_toast(),
            Some(pasting::started_words("studio:%16").as_str())
        );
        feed.say_pasted(&mut app);
        assert_eq!(
            app.live_toast(),
            Some(pasting::started_words("studio:%16").as_str()),
            "nothing is said of an end that has not come"
        );

        feed.perform(
            Path::new("/nonexistent/taw"),
            &mut app,
            &mut Unlent,
            &action,
        )
        .unwrap();
        assert_eq!(app.live_toast(), Some(pasting::UNDER_WAY));

        open.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while app.live_toast() != Some("image pasted into %16 on studio") {
            feed.say_pasted(&mut app);
            assert!(
                Instant::now() < deadline,
                "the toast of the end never came: {:?}",
                app.live_toast()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The app has no client, so it asks tmux for none: a tick reads the sessions and nothing of a client,
    /// and showing what was read reads nothing at all.
    #[test]
    fn a_tick_of_the_app_asks_tmux_for_no_client() {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let theme = theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme;
        let mut app = App::new(&cfg, theme, String::new(), Snapshot::default());
        let mut feed = feed_over(&tmux, &cfg, &paths);
        // A server that is up: a tick reads its word only while there is none, and that read is a
        // display-message too (of the server, not of a client).
        feed.server = "4211 1790000000".to_string();

        feed.tick(&tmux, &mut app);

        let asked = calls(&log);
        assert!(
            asked.iter().any(|call| is_list_read(call)),
            "the tick read the list: {asked:?}"
        );
        let verbs: Vec<&str> = asked.iter().map(|call| call[0].as_str()).collect();
        assert!(
            !verbs.contains(&"display-message") && !verbs.contains(&"list-clients"),
            "a client was looked for or asked: {asked:?}"
        );

        let before = asked.len();
        feed.refresh(&tmux, &mut app);
        assert_eq!(
            calls(&log).len(),
            before,
            "showing what was read reads nothing"
        );
    }

    /// A screen that is lent to nobody: the order of its steps is `lend_through`'s own test.
    pub(super) struct Unlent;
    impl Lending for Unlent {
        fn away(&mut self) {}
        fn back(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        fn drain(&mut self) {}
    }

    /// Goes in at `target` with `came_from` as the session the person came from, over a tmux that knows
    /// `sessions` (target and id): the calls tmux got before the client started (the verbs and what follows), the
    /// client's own command line (`attach-session`, and what follows it), the toast and the session kept for
    /// the next way in.
    fn going_in_over(
        sessions: &[(&str, &str)],
        came_from: Option<&str>,
        target: &str,
    ) -> (
        Vec<Vec<String>>,
        Vec<String>,
        Option<String>,
        Option<String>,
    ) {
        use crate::cli::test_support::{calls, sessions_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = sessions_tmux(dir.path(), sessions);
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let theme = theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme;
        let mut app = App::new(&cfg, theme, String::new(), Snapshot::default());
        let mut feed = feed_over(&tmux, &cfg, &paths);
        feed.last_attached = came_from.map(str::to_string);
        feed.go_in(
            &mut app,
            &mut Unlent,
            actions::Landing {
                target: target.into(),
                pane: None,
                note: None,
            },
        )
        .unwrap();
        let all = calls(&log);
        let at = all
            .iter()
            .position(|call| call[0] == "attach-session")
            .unwrap_or(all.len());
        let attach = all.get(at).cloned().unwrap_or_default();
        let toast = app.toast.as_ref().map(|(words, _)| words.clone());
        // What a gone target shows is the list read again, which is no part of going in.
        let before: Vec<Vec<String>> = all[..at]
            .iter()
            .filter(|call| !is_list_read(call))
            .cloned()
            .collect();
        (before, attach, toast, feed.last_attached.clone())
    }

    /// Going in asks tmux once before the client starts, whether there is a session the person came from or not:
    /// the target's id and the id of the session came from are read in the same call.
    #[test]
    fn going_in_asks_tmux_once() {
        let sessions = [("$3", "$3"), ("=api", "$3"), ("$4", "$4")];
        for came_from in [None, Some("$4")] {
            let (before, attach, toast, _) = going_in_over(&sessions, came_from, "=api");
            assert_eq!(
                before.len(),
                1,
                "came from {came_from:?}: tmux was asked {before:?}"
            );
            assert_eq!(toast, None, "{before:?}");
            assert_eq!(attach[0], "attach-session", "the client started");
        }
    }

    /// Going in says the same as before for every shape of target and of the session came from: the target as
    /// `=name` or as an id, the session came from gone or the same session by another name, and a target that
    /// is gone (told in words, nothing attached, the session kept for the next way in).
    #[test]
    fn going_in_says_what_it_said_with_one_call() {
        let sessions = [("$3", "$3"), ("=api", "$3"), ("$4", "$4"), ("=web", "$4")];
        let line = |parts: &[&str]| parts.iter().map(|p| (*p).to_string()).collect::<Vec<_>>();

        // A target by name, a session came from by id: the client goes through it and switches, and the target's
        // id is kept.
        let (_, attach, toast, kept) = going_in_over(&sessions, Some("$4"), "=api");
        assert_eq!(
            attach,
            line(&[
                "attach-session",
                "-t",
                "$4",
                ";",
                "switch-client",
                "-t",
                "=api"
            ])
        );
        assert_eq!((toast, kept.as_deref()), (None, Some("$3")));

        // A target by id, the session came from by name.
        let (_, attach, _, kept) = going_in_over(&sessions, Some("=web"), "$3");
        assert_eq!(
            attach,
            line(&[
                "attach-session",
                "-t",
                "=web",
                ";",
                "switch-client",
                "-t",
                "$3"
            ])
        );
        assert_eq!(kept.as_deref(), Some("$3"));

        // No session to come from: the plain attach.
        let (_, attach, _, kept) = going_in_over(&sessions, None, "$3");
        assert_eq!(attach, line(&["attach-session", "-t", "$3"]));
        assert_eq!(kept.as_deref(), Some("$3"));

        // The session came from is gone: the plain attach, and the target's id is kept all the same.
        let (_, attach, toast, kept) = going_in_over(&sessions, Some("$9"), "=api");
        assert_eq!(attach, line(&["attach-session", "-t", "=api"]));
        assert_eq!((toast, kept.as_deref()), (None, Some("$3")));

        // The session came from is the target (by id and by name): the plain attach.
        let (_, attach, _, _) = going_in_over(&sessions, Some("=api"), "$3");
        assert_eq!(attach, line(&["attach-session", "-t", "$3"]));
        let (_, attach, _, _) = going_in_over(&sessions, Some("$3"), "=api");
        assert_eq!(attach, line(&["attach-session", "-t", "=api"]));

        // The target is gone: told in words, no client, and what was kept stays kept.
        let (before, attach, toast, kept) = going_in_over(&sessions, Some("$4"), "=gone");
        assert_eq!(toast.as_deref(), Some("that session is gone"));
        assert!(attach.is_empty(), "nothing was attached: {attach:?}");
        assert_eq!(before.len(), 1, "{before:?}");
        assert_eq!(kept.as_deref(), Some("$4"));
    }

    /// A landing that went in reads the sessions once when it is back, not twice (going in shows, and
    /// the landing that called it does not show again); one that did not land shows once too.
    #[test]
    fn a_landing_reads_the_list_once() {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let theme = theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme;
        let mut app = App::new(&cfg, theme, String::new(), Snapshot::default());
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let reads = || calls(&log).iter().filter(|call| is_list_read(call)).count();

        let jump = actions::Action::SwitchWorkspace {
            session: "$3".into(),
        };
        feed.perform(Path::new("/nonexistent/taw"), &mut app, &mut Unlent, &jump)
            .unwrap();
        // The stand-in's log splits a format that holds a newline into more lines: keep the verbs.
        let verbs: Vec<String> = calls(&log)
            .into_iter()
            .map(|call| call[0].clone())
            .filter(|verb| verb.chars().all(|c| c.is_ascii_lowercase() || c == '-'))
            .collect();
        assert!(
            verbs.iter().any(|verb| verb == "attach-session"),
            "the landing went in: {verbs:?}"
        );
        assert_eq!(reads(), 1, "{verbs:?}");

        // A landing that cannot be made says why, and shows once.
        let before = reads();
        let nowhere = actions::Action::OpenProject {
            path: "/nonexistent-dir-for-taw".into(),
        };
        feed.perform(
            Path::new("/nonexistent/taw"),
            &mut app,
            &mut Unlent,
            &nowhere,
        )
        .unwrap();
        assert_eq!(reads(), before + 1);
    }

    /// The first frame is drawn from the read the opening already made: opening the app reads this Mac once, in
    /// one tmux call, and takes the session attached most lately from that same read; showing the first frame
    /// reads nothing more.
    #[test]
    fn opening_the_app_starts_tmux_once() {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let theme = || theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme;

        let mut feed = feed_over(&tmux, &cfg, &paths);
        let entered = std::cell::Cell::new(false);
        let (app, Unlent) = open_app(&mut feed, &cfg, theme(), String::new(), None, || {
            entered.set(true);
            Ok(Unlent)
        })
        .unwrap();
        assert!(entered.get(), "the screen was entered");

        let calls = calls(&log);
        let verbs: Vec<&str> = calls.iter().map(|call| call[0].as_str()).collect();
        assert_eq!(
            verbs,
            ["list-panes"],
            "one process, and it lists everything"
        );
        // The one call carries the sessions, so the cursor still goes to the session attached most lately.
        let list = &calls[0];
        for verb in ["list-windows", "list-sessions", "show-options"] {
            assert!(list.iter().any(|word| word == verb), "{verb}: {list:?}");
        }
        drop(app);
    }

    /// What each action of the app and the popup starts of tmux, counted from a stand-in's log (one line per
    /// process): one read of the list, the opening of the app, one tick with the preview of the pane under the
    /// cursor (the read and the capture), coming back from a session (the same two), and the popup's build with its
    /// client named (the read, the client's last session and theme in it).
    #[test]
    fn the_processes_each_action_starts() {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(
            dir.path(),
            &Stub {
                pane: true,
                ..Stub::default()
            },
        );
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let theme = || theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme;
        let started = |log: &Path| calls(log).len();
        let reset = |log: &Path| std::fs::write(log, "").unwrap();

        let mut feed = feed_over(&tmux, &cfg, &paths);
        feed.read_local();
        let one_read = started(&log);

        reset(&log);
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let (mut app, Unlent) =
            open_app(&mut feed, &cfg, theme(), String::new(), None, || Ok(Unlent)).unwrap();
        // The opening shows the first frame with the preview of the row the cursor is on.
        let opening = started(&log);
        let captures = |log: &Path| {
            calls(log)
                .iter()
                .filter(|call| call[0] == "capture-pane")
                .count()
        };
        assert_eq!(
            captures(&log),
            1,
            "the preview was captured: {:?}",
            calls(&log)
        );

        reset(&log);
        feed.show(&tmux, &mut app);
        let a_tick = started(&log);
        assert_eq!(captures(&log), 1, "{:?}", calls(&log));

        reset(&log);
        feed.came_back(&mut app, &mut Unlent, None, None, None);
        let coming_back = started(&log);

        reset(&log);
        let git = data::GitWorker::new(GIT_TTL);
        data::build(&tmux, &cfg, &git, Some("%5"), Some("/dev/ttys001")).unwrap();
        let the_popup = started(&log);

        assert_eq!(
            [one_read, opening, a_tick, coming_back, the_popup],
            [1, 2, 2, 2, 1],
            "processes per action: a read, the opening, a tick, coming back, the popup"
        );
    }

    /// A call of the stand-in tmux that is a read of the list: the one-call read ([`Tmux::read_listing`]) starts
    /// with `list-panes` and has a `;` followed by `list-sessions` in the same call, which a bare `list-panes -a`
    /// (NextUp's look for a stop) does not. Every count of reads in these tests counts by this.
    fn is_list_read(call: &[String]) -> bool {
        call[0] == "list-panes"
            && call
                .windows(2)
                .any(|pair| pair[0] == ";" && pair[1] == "list-sessions")
    }

    /// A screen that notes what it is done, in order, with the number of calls and of reads (see [`is_list_read`])
    /// the stand-in tmux had logged at that moment, and the words of each loading frame.
    struct Seen {
        events: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
        /// The theme of each loading frame, in order.
        themes: std::rc::Rc<std::cell::RefCell<Vec<theme::Theme>>>,
        tmux_log: std::path::PathBuf,
    }
    impl Seen {
        fn new(tmux_log: &std::path::Path) -> Seen {
            Seen {
                events: Default::default(),
                themes: Default::default(),
                tmux_log: tmux_log.to_path_buf(),
            }
        }
        fn note(&self, what: &str) {
            let calls = crate::cli::test_support::calls(&self.tmux_log);
            let reads = calls.iter().filter(|c| is_list_read(c)).count();
            self.events
                .borrow_mut()
                .push(format!("{what} calls={} reads={reads}", calls.len()));
        }
        fn events(&self) -> Vec<String> {
            self.events.borrow().clone()
        }
    }
    impl Lending for Seen {
        fn away(&mut self) {
            self.note("away");
        }
        fn back(&mut self) -> anyhow::Result<()> {
            self.note("back");
            Ok(())
        }
        fn drain(&mut self) {
            self.note("drain");
        }
        fn loading(&mut self, theme: &theme::Theme, words: &str) {
            self.themes.borrow_mut().push(*theme);
            self.note(&format!("loading ({words})"));
        }
        fn list(&mut self, app: &mut App) {
            // Whether the preview on screen is the one of the row the cursor is on.
            let agrees = app.preview_shows() == app.preview_pane().as_deref();
            self.note(&format!(
                "list preview_agrees={agrees} back_to_tmux={}",
                app.back_to_tmux
            ));
        }
    }

    /// The numbers in a note of [`Seen`]: calls, reads.
    fn counts_of(event: &str) -> (usize, usize) {
        let number = |key: &str| {
            event
                .split(&format!("{key}="))
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|n| n.parse().ok())
                .unwrap_or_else(|| panic!("no {key} in {event}"))
        };
        (number("calls"), number("reads"))
    }

    fn app_with_session<'c>(cfg: &'c Config, id: &str, name: &str) -> App<'c> {
        let theme = theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme;
        let mut snap = Snapshot::default();
        snap.spaces.push(data::SpaceRow {
            session_id: id.into(),
            session_name: name.into(),
            ..Default::default()
        });
        App::new(cfg, theme, String::new(), snap)
    }

    /// Going in says `loading <session>` before the first call to tmux (the has-session), the session named as its
    /// row shows it.
    #[test]
    fn going_in_draws_the_loading_frame_before_the_first_tmux_call() {
        use crate::cli::test_support::{Stub, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let mut app = app_with_session(&cfg, "$3", "api");
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let mut screen = Seen::new(&log);

        feed.go_in(
            &mut app,
            &mut screen,
            actions::Landing {
                target: "$3".into(),
                pane: Some("%1".into()),
                note: None,
            },
        )
        .unwrap();

        let events = screen.events();
        assert_eq!(
            events[0], "loading (loading api) calls=0 reads=0",
            "{events:?}"
        );
        assert!(events[1].starts_with("away"), "{events:?}");
    }

    /// A refusal (the session is gone) after the loading frame leaves the list's toast, drawn at once: nothing is lent.
    #[test]
    fn a_session_that_is_gone_says_so_after_the_loading_frame_and_lends_nothing() {
        use crate::cli::test_support::{Stub, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(
            dir.path(),
            &Stub {
                session_gone: true,
                ..Stub::default()
            },
        );
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let mut app = app_with_session(&cfg, "$3", "api");
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let mut screen = Seen::new(&log);

        feed.go_in(
            &mut app,
            &mut screen,
            actions::Landing {
                target: "$3".into(),
                pane: None,
                note: None,
            },
        )
        .unwrap();

        let events = screen.events();
        let kinds: Vec<&str> = events
            .iter()
            .map(|e| e.split(' ').next().unwrap_or(""))
            .collect();
        assert_eq!(
            kinds,
            ["loading", "drain", "list"],
            "the frame, then the list at once, nothing lent: {events:?}"
        );
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|(t, _)| t == "that session is gone")
        );
    }

    /// Coming back draws the loading frame as soon as the screen is taken back, before tmux is read, and the list's
    /// read comes after it. No wait for the `left` line is made when none is there (counted, never timed).
    #[test]
    fn coming_back_draws_the_loading_frame_before_the_read_and_waits_for_no_line() {
        use crate::cli::test_support::{Stub, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let mut app = app_with_session(&cfg, "$3", "api");
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let mut screen = Seen::new(&log);
        LEFT_SLEEPS.with(|n| n.set(0));

        feed.go_in(
            &mut app,
            &mut screen,
            actions::Landing {
                target: "$3".into(),
                pane: Some("%1".into()),
                note: None,
            },
        )
        .unwrap();

        let events = screen.events();
        let at = |prefix: &str| {
            events
                .iter()
                .position(|e| e.starts_with(prefix))
                .unwrap_or_else(|| panic!("no {prefix} in {events:?}"))
        };
        let (back, loading) = (at("back"), at("loading (loading) "));
        assert!(back < loading, "{events:?}");
        assert_eq!(
            counts_of(&events[loading]),
            counts_of(&events[back]),
            "nothing was asked of tmux between the screen coming back and the frame: {events:?}"
        );
        let reads_after = crate::cli::test_support::calls(&log)
            .iter()
            .filter(|c| is_list_read(c))
            .count();
        assert!(
            reads_after > counts_of(&events[loading]).1,
            "the list is read after the frame: {events:?}"
        );
        assert_eq!(
            LEFT_SLEEPS.with(|n| n.get()),
            0,
            "this Mac's come-back waited for a line that was not there"
        );
    }

    /// What a come-back does, with the events of [`Seen`]: the landing for `$3`, one `go_in` of it.
    fn a_come_back_seen() -> (Vec<String>, usize, usize) {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        // What one read of this Mac costs.
        let mut reference = feed_over(&tmux, &cfg, &paths);
        reference.read_local();
        let one_read = calls(&log).iter().filter(|call| is_list_read(call)).count();
        assert_eq!(
            one_read, 1,
            "one read of this Mac is one call: a count of 0 would pass every check below"
        );
        let mut app = app_with_session(&cfg, "$3", "api");
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let mut screen = Seen::new(&log);
        feed.go_in(
            &mut app,
            &mut screen,
            actions::Landing {
                target: "$3".into(),
                pane: Some("%1".into()),
                note: None,
            },
        )
        .unwrap();
        let total_reads = calls(&log).iter().filter(|call| is_list_read(call)).count();
        (screen.events(), one_read, total_reads)
    }

    /// Coming back, the list is drawn the moment the come-back's read is in: one read between the frame that says
    /// `loading` and the list, and nothing of tmux asked after the list (the loop's tick must not read first).
    #[test]
    fn coming_back_draws_the_list_the_moment_its_read_is_in() {
        let (events, one_read, total_reads) = a_come_back_seen();
        let loading = events
            .iter()
            .rposition(|e| e.starts_with("loading (loading) "))
            .unwrap_or_else(|| panic!("no loading frame in {events:?}"));
        let list = events
            .iter()
            .position(|e| e.starts_with("list"))
            .unwrap_or_else(|| panic!("no list drawn in {events:?}"));
        assert!(loading < list, "{events:?}");
        assert_eq!(
            counts_of(&events[list]).1 - counts_of(&events[loading]).1,
            one_read,
            "one read between the frame and the list: {events:?}"
        );
        assert_eq!(
            counts_of(&events[list]).1,
            total_reads,
            "no read of tmux after the list: {events:?}"
        );
    }

    /// Keys typed while the screen says `loading` are dropped after the come-back's last read, right before the
    /// list's first draw.
    #[test]
    fn what_was_typed_at_the_loading_frame_is_dropped_after_the_read_before_the_list() {
        let (events, _, total_reads) = a_come_back_seen();
        let list = events
            .iter()
            .position(|e| e.starts_with("list"))
            .unwrap_or_else(|| panic!("no list drawn in {events:?}"));
        let drain = events
            .iter()
            .rposition(|e| e.starts_with("drain"))
            .unwrap_or_else(|| panic!("no drain in {events:?}"));
        assert_eq!(
            drain + 1,
            list,
            "the drain is right before the list: {events:?}"
        );
        let loading = events
            .iter()
            .rposition(|e| e.starts_with("loading (loading) "))
            .unwrap();
        assert!(
            counts_of(&events[drain]).1 > counts_of(&events[loading]).1,
            "{events:?}"
        );
        assert_eq!(
            counts_of(&events[drain]).1,
            total_reads,
            "no read of tmux after the drain: {events:?}"
        );
    }

    /// A stand-in tmux that lists two agent panes of one session (`%1` and `%2`), and a come-back to `back_to`
    /// with the cursor on `cursor_on` when the person went in: the events of [`Seen`] and the `capture-pane` calls
    /// the come-back made.
    fn a_come_back_between_panes(cursor_on: &str, back_to: &str) -> (Vec<String>, usize) {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        two_panes_in(dir.path());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let mut feed = feed_over(&tmux, &cfg, &paths);
        feed.read_local();
        let (snap, worktrees) = feed.combined();
        let theme = theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme;
        let mut app = App::new(&cfg, theme, String::new(), snap);
        app.set_worktrees(worktrees);
        assert!(app.cursor_to_pane(cursor_on), "the pane is a row");
        feed.follow_preview(&tmux, &mut app);
        assert_eq!(app.preview_shows(), Some(cursor_on));
        let captured = || {
            calls(&log)
                .iter()
                .filter(|call| call[0] == "capture-pane")
                .count()
        };
        let before = captured();
        let mut screen = Seen::new(&log);
        feed.go_in(
            &mut app,
            &mut screen,
            actions::Landing {
                target: "$0".into(),
                pane: Some(back_to.into()),
                note: None,
            },
        )
        .unwrap();
        (screen.events(), captured() - before)
    }

    /// Makes the stand-in tmux in `dir` list the session `one` (`$0`) with the agent panes `%1` and `%2`.
    fn two_panes_in(dir: &Path) {
        let script = dir.join("tmux");
        let text = std::fs::read_to_string(&script).unwrap();
        let panes = ["%1", "%2"]
            .map(|pane| crate::tmux::listing_line(pane, "title", "claude"))
            .join("\n");
        // The stand-in answers the first case that fits, so each listing's case goes in front of its own.
        let text = text
            .replace(
                "  list-panes)",
                &format!("  list-panes) printf '%s\\n' '{panes}' ;;\n  list-unused-panes)"),
            )
            .replace(
                "  list-sessions)",
                "  list-sessions) printf '$0\\tone\\t/repo\\t1\\t1\\t1700000000\\t\\n' ;;\n  list-unused-sessions)",
            )
            .replace(
                "  list-windows)",
                "  list-windows) printf '@0\\t$0\\t0\\twin\\t1\\t1\\tlayout\\n' ;;\n  list-unused-windows)",
            );
        std::fs::write(&script, text).unwrap();
    }

    /// Coming back to a pane that is not the row the cursor was on, the list's first frame shows the preview of the
    /// row the cursor is on now, not the one it was on before going in; and that costs one `capture-pane`, the one
    /// the come-back's own show makes.
    #[test]
    fn the_list_coming_back_to_another_pane_shows_its_preview_at_once() {
        let (events, captures) = a_come_back_between_panes("%1", "%2");
        let list = events
            .iter()
            .position(|e| e.starts_with("list"))
            .unwrap_or_else(|| panic!("no list drawn in {events:?}"));
        assert!(
            events[list].contains("preview_agrees=true"),
            "the first frame's preview is another pane's: {events:?}"
        );
        assert_eq!(captures, 1, "one capture for the come-back: {events:?}");
    }

    /// Coming back to the pane the cursor was on: the same one capture, no extra call to follow the cursor.
    #[test]
    fn the_list_coming_back_to_the_same_pane_asks_tmux_for_one_capture() {
        let (events, captures) = a_come_back_between_panes("%2", "%2");
        let list = events
            .iter()
            .position(|e| e.starts_with("list"))
            .unwrap_or_else(|| panic!("no list drawn in {events:?}"));
        assert!(events[list].contains("preview_agrees=true"), "{events:?}");
        assert_eq!(captures, 1, "{events:?}");
    }

    /// A hop of a walk that is refused after an attach (the stop went meanwhile): the events of [`Seen`], and how
    /// many reads of this Mac the whole hop made. `session_gone` is the stand-in's read of the session's id failing, and
    /// `pane_gone` its `display-message` of the pane's session failing.
    fn a_refused_hop_seen(go: &str, session_gone: bool, pane_gone: bool) -> (Vec<String>, usize) {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(
            dir.path(),
            &Stub {
                session_gone,
                ..Stub::default()
            },
        );
        if pane_gone {
            let script = dir.path().join("tmux");
            let text = std::fs::read_to_string(&script).unwrap();
            let gone = text.replace(
                "'#{session_id} #{window_id}') echo '$3 @1' ;;",
                "'#{session_id} #{window_id}') exit 1 ;;",
            );
            assert_ne!(gone, text, "the stand-in answers that call");
            std::fs::write(&script, gone).unwrap();
        }
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let mut app = app_with_session(&cfg, "$3", "api");
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let mut screen = Seen::new(&log);
        feed.follow_go(
            &mut app,
            &mut screen,
            Step::Go {
                go: go.into(),
                pane: Some("%1".into()),
            },
        )
        .unwrap();
        let reads = calls(&log).iter().filter(|call| is_list_read(call)).count();
        (screen.events(), reads)
    }

    /// After the refusal of a hop the list is drawn at once: the drain right before it, and no read of tmux after
    /// the draw (the loop's tick would otherwise read a second time first).
    fn assert_the_list_is_drawn_at_once(events: &[String], reads: usize) {
        let list = events
            .iter()
            .position(|e| e.starts_with("list"))
            .unwrap_or_else(|| panic!("no list drawn in {events:?}"));
        assert!(
            events[list - 1].starts_with("drain"),
            "the drain is right before the list: {events:?}"
        );
        assert_eq!(
            counts_of(&events[list]).1,
            reads,
            "no read of tmux after the list: {events:?}"
        );
        assert!(counts_of(&events[list]).1 >= 1, "read first: {events:?}");
    }

    /// A hop to a pane that is gone draws the list at once, after the toast's read.
    #[test]
    fn a_hop_to_a_pane_that_is_gone_draws_the_list_at_once() {
        let (events, reads) = a_refused_hop_seen("%99999", false, true);
        assert_the_list_is_drawn_at_once(&events, reads);
    }

    /// A hop to a session that went between the pane's landing and the attach draws the list at once.
    #[test]
    fn a_hop_to_a_session_that_is_gone_draws_the_list_at_once() {
        let (events, reads) = a_refused_hop_seen("%5", true, false);
        assert!(
            events.iter().any(|e| e.starts_with("loading (loading ")),
            "the hop got as far as the session: {events:?}"
        );
        assert_the_list_is_drawn_at_once(&events, reads);
    }

    /// The first attach from the list whose session went meanwhile: the screen says `loading <session>`, the one
    /// read after the words shows what is there now, and the list is drawn at once, the keys typed at the frame
    /// dropped, as a come-back draws it.
    #[test]
    fn a_first_attach_to_a_session_that_is_gone_draws_the_list_at_once() {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(
            dir.path(),
            &Stub {
                session_gone: true,
                ..Stub::default()
            },
        );
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let mut app = app_with_session(&cfg, "$3", "api");
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let mut screen = Seen::new(&log);
        feed.go_in(
            &mut app,
            &mut screen,
            actions::Landing {
                target: "$3".into(),
                pane: None,
                note: None,
            },
        )
        .unwrap();
        let events = screen.events();
        assert!(
            events.iter().any(|e| e.starts_with("loading (loading ")),
            "{events:?}"
        );
        let reads = calls(&log).iter().filter(|call| is_list_read(call)).count();
        assert_eq!(reads, 1, "one read, the gone session's: {events:?}");
        assert_the_list_is_drawn_at_once(&events, reads);
    }

    /// A landing that failed (nothing to go to): the same. The landing's own look for a stop and the toast's read
    /// come first; no read comes after the list is drawn.
    #[test]
    fn a_landing_that_failed_draws_the_list_at_once() {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let mut app = app_with_session(&cfg, "$3", "api");
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let mut screen = Seen::new(&log);
        feed.perform(
            Path::new("/nonexistent/taw"),
            &mut app,
            &mut screen,
            &actions::Action::NextUp { own: None },
        )
        .unwrap();
        let events = screen.events();
        assert!(
            events.iter().any(|e| e.starts_with("loading (loading")),
            "{events:?}"
        );
        let reads = calls(&log).iter().filter(|call| is_list_read(call)).count();
        assert_eq!(reads, 1, "one read, the toast's: {events:?}");
        assert_the_list_is_drawn_at_once(&events, reads);
    }

    /// With `taw app --go` from the doorway the first frame of the list, drawn by the go's come-back before the loop
    /// starts, already has the end-key hint that says the keys go back to tmux; without a doorway it has none.
    #[test]
    fn the_go_first_frame_has_the_end_key_hint_when_a_doorway_started_it() {
        use crate::cli::test_support::{Stub, stub_tmux};
        for back in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
            let paths = paths_in(dir.path());
            let cfg = Config::default();
            let mut feed = feed_over(&tmux, &cfg, &paths);
            let screen = Seen::new(&log);
            let events = screen.events.clone();
            let go = GoTarget::Pane("%5".into());
            open_going(
                &mut feed,
                &cfg,
                theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme,
                String::new(),
                None,
                back,
                Some((&go, Duration::from_secs(1))),
                || Ok(screen),
            )
            .unwrap();
            let events = events.borrow().clone();
            let list = events
                .iter()
                .find(|e| e.starts_with("list"))
                .unwrap_or_else(|| panic!("no list drawn in {events:?}"));
            assert!(
                list.contains(&format!("back_to_tmux={back}")),
                "back {back}: {events:?}"
            );
        }
    }

    /// A `taw app --go` that is refused (an id that is no id, a pane that is gone, a target the go cannot take) draws
    /// the list from the read that opening the app made: one read of this Mac in all, not a second under the
    /// loading frame.
    #[test]
    fn a_refused_go_at_the_start_reads_the_list_once() {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let targets = [
            GoTarget::Machine {
                machine: "studio".into(),
                id: "nonsense".into(),
            },
            GoTarget::Pane("%99999".into()),
            GoTarget::Last,
        ];
        for go in targets {
            let dir = tempfile::tempdir().unwrap();
            let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
            if matches!(go, GoTarget::Pane(_)) {
                // The pane's session is not answered: the pane is gone.
                let script = dir.path().join("tmux");
                let text = std::fs::read_to_string(&script).unwrap();
                let gone = text.replace(
                    "'#{session_id} #{window_id}') echo '$3 @1' ;;",
                    "'#{session_id} #{window_id}') exit 1 ;;",
                );
                assert_ne!(gone, text, "the stand-in answers that call");
                std::fs::write(&script, gone).unwrap();
            }
            let paths = paths_in(dir.path());
            let cfg = Config::default();
            let mut feed = feed_over(&tmux, &cfg, &paths);
            let screen = Seen::new(&log);
            open_going(
                &mut feed,
                &cfg,
                theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme,
                String::new(),
                None,
                false,
                Some((&go, Duration::from_secs(1))),
                || Ok(screen),
            )
            .unwrap();
            let all = calls(&log);
            let verbs: Vec<&str> = all.iter().map(|call| call[0].as_str()).collect();
            let reads = all.iter().filter(|call| is_list_read(call)).count();
            assert_eq!(reads, 1, "{go:?}: {verbs:?}");
            assert!(
                all.iter().all(|call| call[0] != "attach-session"),
                "{go:?} was refused: {verbs:?}"
            );
        }
    }

    /// A landing that makes a session (a project opened) says `loading` before its first call to tmux, the
    /// `new-session` among them.
    #[test]
    fn a_landing_that_makes_a_session_says_loading_before_its_first_tmux_call() {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let mut cfg = Config::default();
        cfg.sessions.zoxide = false;
        let project = dir.path().join("fresh-project");
        std::fs::create_dir(&project).unwrap();
        let mut app = app_with_session(&cfg, "$3", "api");
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let mut screen = Seen::new(&log);

        feed.perform(
            Path::new("/nonexistent/taw"),
            &mut app,
            &mut screen,
            &actions::Action::OpenProject {
                path: project.display().to_string(),
            },
        )
        .unwrap();

        let events = screen.events();
        assert!(
            events[0].starts_with("loading (") && events[0].ends_with("calls=0 reads=0"),
            "the first thing is the frame, before any call: {events:?}"
        );
        assert!(
            calls(&log).iter().any(|call| call[0] == "new-session"),
            "the session was made, after the frame"
        );
    }

    /// Back says `loading` before it asks tmux for the pane it goes in at.
    #[test]
    fn back_says_loading_before_it_asks_tmux_for_its_pane() {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let mut app = app_with_session(&cfg, "$3", "api");
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let mut screen = Seen::new(&log);

        feed.go_back_in(&mut app, &mut screen, "%5").unwrap();

        let events = screen.events();
        assert!(
            events[0].starts_with("loading (") && events[0].ends_with("calls=0 reads=0"),
            "the first thing is the frame, before any call: {events:?}"
        );
        assert!(!calls(&log).is_empty(), "tmux was asked after the frame");
    }

    /// With `[theme] auto_switch` and a pane of its own, the app asks which theme its client wants before the start's
    /// loading frame and draws the frame in it; with no pane of its own it asks nothing, and the frame is `name`'s.
    #[test]
    fn the_start_frame_is_in_the_theme_the_client_asks_for() {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg: Config = toml::from_str(
            "[theme]\nname = \"nord\"\nauto_switch = true\ndark_name = \"dracula\"\nlight_name = \"solarized\"\n",
        )
        .unwrap();
        let name_theme = theme::resolve("nord", &cfg.theme.custom).theme;
        let dark_theme = theme::resolve("dracula", &cfg.theme.custom).theme;
        let frames = |own_pane: Option<&str>| {
            let mut feed = feed_over(&tmux, &cfg, &paths);
            feed.own_pane = own_pane.map(str::to_string);
            let screen = Seen::new(&log);
            let (events, themes) = (screen.events.clone(), screen.themes.clone());
            let before = calls(&log).len();
            let _opened = open_app(
                &mut feed,
                &cfg,
                name_theme,
                String::new(),
                None,
                move || Ok(screen),
            )
            .unwrap();
            let events = events.borrow().clone();
            let themes = themes.borrow().clone();
            (events, themes, before)
        };

        let (events, themes, before) = frames(Some("%5"));
        assert_eq!(themes, [dark_theme], "{events:?}");
        let (frame_calls, _) = counts_of(&events[0]);
        assert!(
            frame_calls > before
                && calls(&log)[before..frame_calls]
                    .iter()
                    .all(|call| call[0] == "display-message"),
            "one question about the client's theme came before the frame: {events:?}"
        );

        let (events, themes, before) = frames(None);
        assert_eq!(themes, [name_theme], "{events:?}");
        assert_eq!(
            counts_of(&events[0]).0,
            before,
            "no call before the frame: {events:?}"
        );
    }

    /// The line this Mac's key back wrote is found by the one look, and its pane is where the cursor goes.
    #[test]
    fn the_line_already_in_the_file_is_found_without_a_wait() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let mut tail = files::EventTail::at_end(&paths);
        files::append_event(&paths, &left("h1", "%77"));
        LEFT_SLEEPS.with(|n| n.set(0));
        let found = left_line(&mut tail, "h1", Duration::ZERO);
        assert_eq!(found.map(|l| l.pane), Some("%77".to_string()));
        assert_eq!(LEFT_SLEEPS.with(|n| n.get()), 0);
        // The positive half of the counter: a wait that has time to spend sleeps.
        assert!(left_line(&mut tail, "h1", Duration::from_millis(60)).is_none());
        assert!(LEFT_SLEEPS.with(|n| n.get()) >= 1, "a real wait sleeps");
    }

    /// App start enters the screen and draws `loading` before the first read of tmux.
    #[test]
    fn the_app_starts_with_the_loading_frame_before_its_first_read() {
        use crate::cli::test_support::{Stub, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let screen = Seen::new(&log);
        let events = screen.events.clone();
        let notes = events.clone();
        let (_app, _screen) = open_app(
            &mut feed,
            &cfg,
            theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme,
            String::new(),
            None,
            move || {
                notes.borrow_mut().push("entered".to_string());
                Ok(screen)
            },
        )
        .unwrap();
        let events = events.borrow().clone();
        assert_eq!(events[0], "entered", "{events:?}");
        assert_eq!(events[1], "loading (loading) calls=0 reads=0", "{events:?}");
        assert!(
            !crate::cli::test_support::calls(&log).is_empty(),
            "the first read came after"
        );
    }

    #[test]
    fn the_words_of_a_go_name_the_session_as_its_row_does() {
        let cfg = Config::default();
        let mut snap = Snapshot::default();
        snap.spaces.push(data::SpaceRow {
            session_id: "$3".into(),
            session_name: "api".into(),
            ..Default::default()
        });
        snap.panes.push(data::PaneRow {
            pane_id: "%7".into(),
            session_id: "$3".into(),
            ..Default::default()
        });
        let _ = &cfg;
        assert_eq!(going_words(&snap, "$3"), "loading api");
        assert_eq!(going_words(&snap, "%7"), "loading api");
        assert_eq!(going_words(&snap, "=api"), "loading api");
        assert_eq!(going_words(&snap, "=new-one"), "loading new-one");
        assert_eq!(going_words(&snap, "$9"), view::LOADING);
        assert_eq!(
            landing_words(
                &snap,
                &actions::Action::SwitchWorkspace {
                    session: "$3".into()
                }
            ),
            "loading api"
        );
        assert_eq!(
            landing_words(&snap, &actions::Action::NextUp { own: None }),
            view::LOADING
        );
    }

    /// A screen that, on its first return, has the key back's line written with a `go` on to another stop, as the
    /// key in the client does when it walks on.
    struct WalksOn {
        paths: Paths,
        holder: String,
        go: String,
        sent: bool,
    }
    impl Lending for WalksOn {
        fn away(&mut self) {}
        fn back(&mut self) -> anyhow::Result<()> {
            if !std::mem::replace(&mut self.sent, true) {
                files::append_event(
                    &self.paths,
                    &Down::Left(crate::machine::wire::Left {
                        holder: self.holder.clone(),
                        pane: "%1".into(),
                        go: Some(self.go.clone()),
                        session: None,
                        last: None,
                    }),
                );
            }
            Ok(())
        }
        fn drain(&mut self) {}
    }

    /// `--go %7` (a go on this Mac) follows the walk the key in its client asks for, as every other way into a
    /// client does: the first attach ends with a line that names `%9`, and `%9` is gone into once, after it.
    #[test]
    fn a_go_on_this_mac_follows_the_walk_the_client_asks_for() {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let theme = theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme;
        let mut app = App::new(&cfg, theme, String::new(), Snapshot::default());
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let mut screen = WalksOn {
            paths: paths.clone(),
            holder: feed.record.holder().to_string(),
            go: "%9".into(),
            sent: false,
        };
        feed.go_first(
            &mut app,
            &mut screen,
            &GoTarget::Pane("%7".into()),
            Duration::ZERO,
        )
        .unwrap();
        let all = calls(&log);
        let count = |verb: &str| all.iter().filter(|c| c[0] == verb).count();
        assert_eq!(count("attach-session"), 2, "{all:?}");
        let selected = |pane: &str| {
            all.iter()
                .filter(|c| c[0] == "select-pane" && c.contains(&pane.to_string()))
                .count()
        };
        assert_eq!((selected("%7"), selected("%9")), (1, 1), "{all:?}");
    }

    fn sessions_at(attached: &[(&str, u64)]) -> Vec<SessionInfo> {
        attached
            .iter()
            .map(|(id, at)| SessionInfo {
                session_id: (*id).into(),
                session_name: String::new(),
                session_path: String::new(),
                session_attached: 0,
                session_windows: 1,
                session_group_size: 0,
                active_window_id: String::new(),
                session_last_attached: *at,
            })
            .collect()
    }

    /// `last` is the session attached most lately; among equals (never attached: all 0) the first listed; with
    /// no session, the one `make` made, by name; and a failure to make one is its words.
    #[test]
    fn last_is_the_session_attached_most_lately_or_the_one_made() {
        let never = || -> Result<String, String> { panic!("a session exists: none is made") };
        assert_eq!(
            pick_last(&sessions_at(&[("$1", 5), ("$2", 9), ("$3", 7)]), never),
            Ok(GoTarget::Session("$2".into()))
        );
        assert_eq!(
            pick_last(&sessions_at(&[("$4", 0), ("$2", 0)]), never),
            Ok(GoTarget::Session("$4".into()))
        );
        assert_eq!(
            pick_last(&[], || Ok("proj".into())),
            Ok(GoTarget::Session("=proj".into()))
        );
        assert_eq!(
            pick_last(&[], || Err("no directory".into())),
            Err("no directory".to_string())
        );
    }

    /// A listing of the sessions that fails for any reason but "no server running" is a refusal with its words
    /// and makes no session; "no server running" makes one, as an empty list does.
    #[test]
    fn a_failed_listing_of_the_sessions_makes_no_session_and_no_server_makes_one() {
        let never = || -> Result<String, String> { panic!("the listing failed: none is made") };
        let failed = anyhow::anyhow!("tmux list-windows timed out after 5s");
        assert_eq!(
            last_of(Err(failed), never),
            Err("tmux list-windows timed out after 5s".to_string())
        );
        let no_server = anyhow::anyhow!("no server running on /tmp/tmux-501/default");
        assert_eq!(
            last_of(Err(no_server), || Ok("proj".into())),
            Ok(GoTarget::Session("=proj".into()))
        );
        assert_eq!(
            last_of(Ok(sessions_at(&[("$1", 5)])), never),
            Ok(GoTarget::Session("$1".into()))
        );
    }

    /// A failure to go to `last` and a `[machines]` doubt are both said, the failure first; with one only, that
    /// one; with none, nothing.
    #[test]
    fn the_first_words_keep_the_failure_and_the_machines_doubt() {
        let words = |a: Option<&str>, b: Option<&str>| {
            first_words(a.map(str::to_string), b.map(str::to_string))
        };
        assert_eq!(
            words(Some("no directory"), Some("[machines] is not a table")).as_deref(),
            Some("no directory; [machines] is not a table")
        );
        assert_eq!(
            words(Some("no directory"), None).as_deref(),
            Some("no directory")
        );
        assert_eq!(words(None, Some("bad table")).as_deref(), Some("bad table"));
        assert_eq!(words(None, None), None);
    }

    /// Back from an attach that went in the app says nothing of the landing's note (it was about going in); with
    /// a failed attach the note goes in front of the reason as the popup's does.
    /// Mutation: `back_words` says the note again when the attach went in (`(Some(words), None)`).
    #[test]
    fn coming_back_from_an_attach_that_went_in_says_no_note() {
        assert_eq!(back_words(None, None), None);
        assert_eq!(back_words(Some("created worktree x"), None), None);
        assert_eq!(
            back_words(None, Some("tmux ended the attach with exit status: 1")).as_deref(),
            Some("tmux ended the attach with exit status: 1")
        );
        assert_eq!(
            back_words(Some("created worktree x"), Some("that session is gone")).as_deref(),
            Some("created worktree x (that session is gone)")
        );

        // Through go_in, with an attach that went in (the stand-in tmux's attach ends with 0): no toast at all.
        use crate::cli::test_support::{Stub, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, _) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let theme = theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme;
        let mut app = App::new(&cfg, theme, String::new(), Snapshot::default());
        let mut feed = feed_over(&tmux, &cfg, &paths);
        feed.go_in(
            &mut app,
            &mut Unlent,
            actions::Landing {
                target: "$3".into(),
                pane: None,
                note: Some("created worktree x".into()),
            },
        )
        .unwrap();
        assert_eq!(app.toast.as_ref().map(|(words, _)| words.as_str()), None);
    }

    /// A landing that fails before going in (`n` on a folder that went) says why at once and hands nothing
    /// over: the screen is never lent and no client is started, so nothing waits for a way back.
    /// Mutation: the `Err(words)` arm of `perform` goes in anyway.
    #[test]
    fn a_landing_that_fails_before_going_in_says_so_at_once_and_lends_nothing() {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let theme = theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme;
        let mut app = App::new(&cfg, theme, String::new(), Snapshot::default());
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let mut screen = Seen::new(&log);
        let action = actions::Action::OpenProject {
            path: dir.path().join("gone").display().to_string(),
        };

        feed.perform(
            Path::new("/nonexistent/taw"),
            &mut app,
            &mut screen,
            &action,
        )
        .unwrap();

        let events = screen.events();
        assert!(
            app.live_toast().is_some_and(|words| !words.is_empty()),
            "no failure said: {events:?}"
        );
        assert!(!events.iter().any(|event| event == "away"), "{events:?}");
        assert!(
            !calls(&log).iter().any(|call| call[0] == "attach-session"),
            "{:?}",
            calls(&log)
        );
    }

    /// A session that went between the landing and the attach: Back, which came for its pane, forgets the
    /// pane (the next Back ends the app); a landing that is not Back's leaves it.
    #[test]
    fn a_session_that_went_before_the_attach_is_forgotten_by_back() {
        use crate::cli::test_support::{Stub, stub_tmux};
        use crate::tui::app::Mode;
        let dir = tempfile::tempdir().unwrap();
        let (tmux, _) = stub_tmux(
            dir.path(),
            &Stub {
                session_gone: true,
                ..Stub::default()
            },
        );
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let theme = theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme;
        let mut app = App::new(&cfg, theme, String::new(), Snapshot::default());
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let landing = |pane: &str| actions::Landing {
            target: "$3".into(),
            pane: Some(pane.into()),
            note: None,
        };

        // Another pane's landing (a menu jump) does not touch what Back would go in at.
        app.mode = Mode::App {
            came_from: Some("%121".into()),
        };
        feed.go_in(&mut app, &mut Unlent, landing("%999")).unwrap();
        assert_eq!(app.came_from(), Some("%121"));

        // Back's own landing: the pane went with its session.
        feed.go_in(&mut app, &mut Unlent, landing("%121")).unwrap();
        assert_eq!(
            app.toast.as_ref().map(|(words, _)| words.as_str()),
            Some("that session is gone")
        );
        assert_eq!(app.came_from(), None);
    }

    /// An attach that names no pane to come back to still closes a filter typed before going in.
    #[test]
    fn a_landing_with_no_pane_still_closes_the_filter() {
        use crate::cli::test_support::{Stub, stub_tmux};
        use crate::tui::input::Input;
        let dir = tempfile::tempdir().unwrap();
        let (tmux, _) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let theme = theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme;
        let mut app = App::new(&cfg, theme, String::new(), Snapshot::default());
        let mut feed = feed_over(&tmux, &cfg, &paths);
        app.filter = Some(Input::new("one"));
        assert!(app.filter.is_some());

        feed.go_in(
            &mut app,
            &mut Unlent,
            actions::Landing {
                target: "$3".into(),
                pane: None,
                note: None,
            },
        )
        .unwrap();

        assert!(app.filter.is_none(), "the filter was closed");
        assert!(app.is_app());
    }

    fn left(holder: &str, pane: &str) -> Down {
        Down::Left(crate::machine::wire::Left {
            holder: holder.into(),
            pane: pane.into(),
            go: None,
            session: None,
            last: None,
        })
    }

    pub(super) fn paths_in(dir: &std::path::Path) -> Paths {
        Paths::rooted_at(dir.join("config"), dir.join("state"))
    }

    /// The line the key back writes is the one addressed to this app's holder, and only a line written
    /// after the tail started is news.
    #[test]
    fn the_left_line_is_the_one_for_this_app_and_written_after_the_tail_began() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        files::append_event(&paths, &left("mac-1", "%old"));
        let mut tail = files::EventTail::at_end(&paths);
        files::append_event(&paths, &left("mac-2", "%theirs"));
        files::append_event(&paths, &left("mac-1", "%mine"));
        assert_eq!(
            left_line(&mut tail, "mac-1", Duration::ZERO)
                .map(|left| left.pane)
                .as_deref(),
            Some("%mine")
        );
        // Read: the next look has nothing, and with no wait it does not wait.
        assert_eq!(left_line(&mut tail, "mac-1", Duration::ZERO), None);
    }

    /// A line that comes a little after the client ended is waited for and found.
    #[test]
    fn a_left_line_that_comes_late_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let mut tail = files::EventTail::at_end(&paths);
        let later = paths.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            files::append_event(&later, &left("mac-1", "%late"));
        });
        let found = left_line(&mut tail, "mac-1", Duration::from_secs(20));
        writer.join().unwrap();
        assert_eq!(found.map(|left| left.pane).as_deref(), Some("%late"));
    }

    /// The record says which client the app waits for while it attaches, and says none after.
    #[test]
    fn the_record_names_the_client_while_it_lives_and_no_one_after() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let mut record = Record::write(&paths);
        let pid = std::process::id();
        record.attached(4242, "/dev/ttys009", "");
        let read = files::read_app_record(&paths, pid).unwrap();
        assert_eq!(
            (read.client_pid, read.client_tty.as_str()),
            (4242, "/dev/ttys009")
        );
        assert_eq!(read.inside, "", "a client of this Mac is inside no machine");
        assert_eq!(read.holder, record.holder());
        record.detached();
        let read = files::read_app_record(&paths, pid).unwrap();
        assert_eq!((read.client_pid, read.client_tty.as_str()), (0, ""));
        record.remove();
        assert!(files::read_app_record(&paths, pid).is_none());
    }

    /// The record names the machine the client is inside for the time of the attach, and clears it after.
    #[test]
    fn the_record_names_the_machine_the_client_is_inside_and_clears_it_after() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let mut record = Record::write(&paths);
        let pid = std::process::id();
        assert_eq!(files::read_app_record(&paths, pid).unwrap().inside, "");
        record.attached(4242, "/dev/ttys009", "studio");
        let read = files::read_app_record(&paths, pid).unwrap();
        assert_eq!(read.inside, "studio");
        assert_eq!(read.client_pid, 4242, "the client is named with it");
        record.detached();
        let read = files::read_app_record(&paths, pid).unwrap();
        assert_eq!((read.inside.as_str(), read.client_pid), ("", 0));
    }

    /// A line that arrives while the client still runs is kept, and only the ones addressed to this app: the
    /// tick and the wait both take what is announced, and the toasts are dropped as before.
    #[test]
    fn a_left_line_for_this_app_is_kept_and_another_apps_is_dropped() {
        use crate::cli::test_support::{Stub, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, _) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let mine = feed.record.holder().to_string();
        let line = |holder: &str, pane: &str| crate::machine::wire::Left {
            holder: holder.into(),
            pane: pane.into(),
            go: None,
            session: None,
            last: None,
        };
        feed.hub
            .announce(0, Default::default(), line("mac-9999", "%1"));
        feed.hub.announce(1, Default::default(), line(&mine, "%2"));
        feed.take_announced();
        assert_eq!(feed.hub.waiting(), (0, 0), "everything was taken");
        assert_eq!(
            feed.lefts,
            vec![(1, line(&mine, "%2"))],
            "only mine is kept"
        );

        // The cap: the newest KEPT_LEFTS stay.
        for n in 0..KEPT_LEFTS + 4 {
            feed.hub
                .announce(0, Default::default(), line(&mine, &format!("%{}", 10 + n)));
        }
        feed.take_announced();
        assert_eq!(feed.lefts.len(), KEPT_LEFTS);
        assert_eq!(
            feed.lefts.last().map(|(_, left)| left.pane.clone()),
            Some(format!("%{}", 10 + KEPT_LEFTS + 3))
        );

        // The wait takes them too, while the client runs.
        feed.lefts.clear();
        feed.hub.announce(0, Default::default(), line(&mine, "%3"));
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("2")
            .spawn()
            .unwrap();
        let _guard = KillOnDrop(child.id() as libc::pid_t);
        let pid = child.id();
        // The wait looks every `WAIT_LOOK`, and the client runs much longer than that (long enough for a test
        // thread that a loaded machine did not run for a second): the line is taken, and kept, while it runs.
        let _ = feed.wait_for(pid, false, None);
        let _ = child.try_wait();
        assert_eq!(feed.lefts, vec![(0, line(&mine, "%3"))]);
    }

    /// A record dropped without the call (a panic, an error return) leaves its file, which the supervisor
    /// reads after a crash for the client the app had; only the call takes it away.
    #[test]
    fn a_record_is_removed_by_the_call_and_not_by_being_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let pid = std::process::id();
        let mut record = Record::write(&paths);
        record.attached(4242, "/dev/ttys009", "");
        drop(record);
        let left = files::read_app_record(&paths, pid).expect("the file is still there");
        assert_eq!(left.client_pid, 4242, "with what the supervisor reads");

        let record = Record::write(&paths);
        record.remove();
        assert!(files::read_app_record(&paths, pid).is_none());
    }

    /// Ends the pid it holds, if it is still a child of this process that has not been reaped, when dropped: a
    /// test that starts a child owns it. A pid that the code under test reaped is left alone, since it may have
    /// been given to another process since.
    pub(super) struct KillOnDrop(pub(super) libc::pid_t);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if self.0 <= 0 {
                return;
            }
            let mut status: libc::c_int = 0;
            // SAFETY: `waitpid` with WNOHANG of a pid this test started: 0 says it is still our child and not
            // yet reaped, so the kill goes to that child and not to a pid that was given away; the blocking
            // wait after the kill is for that same child.
            unsafe {
                if libc::waitpid(self.0, &mut status, libc::WNOHANG) == 0 {
                    libc::kill(self.0, libc::SIGKILL);
                    libc::waitpid(self.0, &mut status, 0);
                }
            }
        }
    }

    /// Waits (20 s) until the client `pid`, a child of this process, no longer runs: `waitpid` answers other than
    /// 0 (it was reaped by the wait under test, or is reaped by this poll: either is "ended"). Panics with what
    /// `ps` says of it.
    pub(super) fn wait_until_not_running(pid: libc::pid_t, what: &str) {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let mut status: libc::c_int = 0;
            // SAFETY: `waitpid` with WNOHANG, with a status of its own to write to.
            if unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } != 0 {
                return;
            }
            assert!(
                Instant::now() < until,
                "{what}: the client {pid} still runs: {}",
                String::from_utf8_lossy(
                    &std::process::Command::new("/bin/ps")
                        .args(["-o", "pid=,ppid=,stat=,args=", "-p", &pid.to_string()])
                        .output()
                        .map(|out| out.stdout)
                        .unwrap_or_default()
                )
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A wait for a client ends it when the app's supervisor is gone: the client is told to end and is gone (reaped
    /// by the wait itself: `waitpid` answers -1, no child of ours, right after it returns), and the wait gives an
    /// error, well before the client would have ended by itself.
    #[test]
    fn waiting_for_a_client_ends_it_when_the_supervisor_is_gone() {
        use crate::cli::test_support::{Stub, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, _) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let mut feed = feed_over(&tmux, &cfg, &paths);
        // This process is never its own parent.
        feed.record.record.supervisor = std::process::id();
        assert!(
            feed.record.orphaned(),
            "the premise: the supervisor is gone"
        );
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("5")
            .spawn()
            .expect("sleep starts");
        let guard = KillOnDrop(child.id() as libc::pid_t);
        let started = Instant::now();
        let ended = feed.wait_for(child.id(), false, None);
        let took = started.elapsed();
        assert!(ended.is_err(), "the wait ended with {ended:?}");
        assert!(took < Duration::from_secs(3), "the wait took {took:?}");
        assert_eq!(
            reap_answer(guard.0),
            -1,
            "the wait reaped the client (a poll that reaps it is not the wait's)"
        );
        let _ = child.try_wait();
    }

    /// What `waitpid(pid, WNOHANG)` answers now: the pid when it reaps it, 0 for a child that still runs, and -1
    /// for a pid that is not a child (already reaped).
    fn reap_answer(pid: libc::pid_t) -> libc::pid_t {
        let mut status: libc::c_int = 0;
        // SAFETY: `waitpid` with WNOHANG, with a status of its own to write to.
        unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) }
    }

    /// A shell that ignores `SIGHUP` and waits for a line that never comes, owned by the test. It says `ready`
    /// once the trap is set, so the test does not signal it before.
    fn stubborn_client(dir: &std::path::Path) -> (std::process::Child, KillOnDrop) {
        use std::process::Stdio;
        let ready = dir.join("ready");
        let child = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                "trap '' HUP; echo ready > '{}'; read line",
                ready.display()
            ))
            .stdin(Stdio::piped())
            .spawn()
            .expect("sh starts");
        let guard = KillOnDrop(child.id() as libc::pid_t);
        let until = Instant::now() + Duration::from_secs(20);
        while std::fs::read_to_string(&ready).map_or(true, |text| !text.ends_with('\n')) {
            assert!(Instant::now() < until, "the shell never said it was ready");
            std::thread::sleep(Duration::from_millis(20));
        }
        (child, guard)
    }

    /// A client that ends on `SIGHUP` is reaped by `end_the_client`, which says so, local or remote; and the wait
    /// loop is what reaps it (`waitpid` then answers -1).
    #[test]
    fn ending_a_client_that_ends_on_hangup_says_it_was_reaped() {
        for remote in [false, true] {
            let mut child = std::process::Command::new("/bin/sleep")
                .arg("5")
                .spawn()
                .expect("sleep starts");
            let guard = KillOnDrop(child.id() as libc::pid_t);
            assert_eq!(
                end_the_client(guard.0, libc::SIGHUP, remote),
                End::Gone,
                "remote={remote}: a client that ends on SIGHUP is reaped"
            );
            assert_eq!(
                reap_answer(guard.0),
                -1,
                "remote={remote}: reaped by the call"
            );
            let _ = child.try_wait();
        }
    }

    /// An ssh that ignores `SIGHUP` is killed after the wait and reaped; a tmux client that does is left
    /// running (and the answer says it was not reaped).
    #[test]
    fn an_ssh_that_ignores_hangup_is_killed_and_a_tmux_client_is_left() {
        let dir = tempfile::tempdir().unwrap();
        let (_remote_child, remote_guard) = stubborn_client(dir.path());
        let started = Instant::now();
        assert_eq!(
            end_the_client(remote_guard.0, libc::SIGHUP, true),
            End::Killed,
            "an ssh that ignores SIGHUP is killed"
        );
        assert!(
            started.elapsed() >= CLIENT_END_WAIT,
            "the kill comes after the polite wait, not instead of it"
        );
        assert_eq!(reap_answer(remote_guard.0), -1, "it is gone");

        let other = tempfile::tempdir().unwrap();
        let (_local_child, local_guard) = stubborn_client(other.path());
        assert_eq!(
            end_the_client(local_guard.0, libc::SIGHUP, false),
            End::Running,
            "a tmux client that ignores SIGHUP is not reaped"
        );
        assert_eq!(
            reap_answer(local_guard.0),
            0,
            "and it is left running (the positive half: it is our child, still there)"
        );
    }

    /// An attach with a machine runs an ssh; one with none, this Mac's tmux client. The restore bytes are only
    /// for an ssh that is gone.
    #[test]
    fn only_an_attach_with_a_machine_is_remote_and_puts_the_terminal_away_once_gone() {
        assert!(is_remote("studio"));
        assert!(!is_remote(""));
        assert!(puts_away_after(true, End::Gone));
        assert!(
            puts_away_after(true, End::Killed),
            "a killed ssh runs no more"
        );
        assert!(
            !puts_away_after(true, End::Running),
            "never over a live ssh"
        );
        for end in [End::Gone, End::Killed, End::Running] {
            assert!(
                !puts_away_after(false, end),
                "{end:?}: a tmux client's server does it"
            );
            assert_eq!(
                puts_modes_back_after(true, end),
                end == End::Killed,
                "{end:?}: only a killed ssh left the modes it set"
            );
            assert!(!puts_modes_back_after(false, end), "{end:?}: local");
        }
    }

    /// The guard of a client that ends on its hang-up (a tmux client of this Mac: it puts back the lent modes, which
    /// show nothing typed, as it ends) puts the modes the app found back once the client is gone, while the terminal
    /// is still in the group it had at the attach; and it leaves them alone when another group has the terminal
    /// then (a shell that took it back owns its modes). Run in forked children that have the pty as their
    /// controlling terminal, as the guard has the terminal of its app.
    #[test]
    fn the_guard_puts_the_found_modes_back_once_the_client_is_gone_while_the_group_still_has_the_terminal()
     {
        for (other_group_has_it, echo_back) in [(false, true), (true, false)] {
            let (mut master, mut slave) = (-1, -1);
            // SAFETY: `openpty` writes the two descriptors; the nulls are its defaults.
            assert_eq!(
                unsafe {
                    libc::openpty(
                        &mut master,
                        &mut slave,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                },
                0,
                "no pseudo terminal"
            );
            let found = crate::tui::read_modes(slave).expect("no modes to read");
            // Read through the master: the slave is revoked when the guard, which made it its controlling
            // terminal, ends as the leader of its session.
            let echo = || crate::tui::read_modes(master).unwrap().c_lflag & libc::ECHO != 0;
            assert!(echo(), "found with echo (the positive half)");
            // What the client's end leaves: the lent modes.
            crate::tui::set_modes(slave, &crate::tui::lent_modes(&found));
            assert!(!echo(), "lent without echo (the positive half)");
            let mut client = Command::new("/bin/sh")
                .args(["-c", "exec sleep 30"])
                .spawn()
                .unwrap();
            let client_pid = client.id() as libc::pid_t;
            // SAFETY: the forked child calls only async-signal-safe functions (`setsid`, `ioctl`, `dup2`,
            // `tcgetpgrp`, `setpgid` and what `guard_run` calls) and ends with `_exit`.
            let guard = unsafe { libc::fork() };
            assert!(guard >= 0, "fork failed");
            if guard == 0 {
                // SAFETY: as above.
                unsafe {
                    libc::setsid();
                    libc::ioctl(slave, libc::TIOCSCTTY as _, 0);
                    libc::dup2(slave, 0);
                    let foreground = libc::tcgetpgrp(0);
                    // A group that is not the terminal's foreground is another group's attach: the check fails.
                    let at_attach = if other_group_has_it {
                        foreground + 1
                    } else {
                        foreground
                    };
                    guard_run(0, 0, client_pid, &[], Some(&found), at_attach);
                }
            }
            let ended = client.wait().unwrap();
            let mut status = 0;
            // SAFETY: `waitpid` of the guard this test forked.
            unsafe { libc::waitpid(guard, &mut status, 0) };
            let back = echo();
            // SAFETY: closing the descriptors this test made, once.
            unsafe {
                libc::close(master);
                libc::close(slave);
            }
            assert!(!ended.success(), "the client was not hung up: {ended:?}");
            assert_eq!(
                back, echo_back,
                "other group has the terminal: {other_group_has_it}"
            );
        }
    }

    /// The pids a test started and has not reaped: killed by pid (never by name) when the test panics.
    struct Running(Vec<libc::pid_t>);
    impl Running {
        /// `pid` has been waited for: it is no longer this guard's to kill (its number may be another process's).
        fn reaped(&mut self, pid: libc::pid_t) {
            self.0.retain(|held| *held != pid);
        }
    }
    impl Drop for Running {
        fn drop(&mut self) {
            for pid in &self.0 {
                // SAFETY: a process this test started and has not yet waited for, so its pid is still its own.
                unsafe { libc::kill(*pid, libc::SIGKILL) };
            }
        }
    }

    /// `ClientGuard::start` gives the guard it forks the modes the app found, for a client of this Mac as well as an
    /// ssh: the app (the process that called `start`) ends, the guard ends the client and puts the found modes back on
    /// the terminal, whose foreground group is the one it had at the attach. Run in a forked session that has a pty as
    /// its terminal; the process that calls `start` is not the session's leader, so that its end leaves the terminal
    /// alive for the guard (the leader waits on a pipe until the test is done).
    #[test]
    fn the_guard_started_for_a_local_client_puts_the_found_modes_back() {
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: `openpty` writes the two descriptors; the nulls are its defaults.
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0,
            "no pseudo terminal"
        );
        // Not inherited by a process another test starts meanwhile: it would hold the pipe's end open.
        close_on_exec(&[master, slave]);
        let found = crate::tui::read_modes(slave).expect("no modes to read");
        let echo = || crate::tui::read_modes(master).unwrap().c_lflag & libc::ECHO != 0;
        assert!(echo(), "found with echo (the positive half)");
        // What the client's end leaves: the lent modes.
        crate::tui::set_modes(slave, &crate::tui::lent_modes(&found));
        assert!(!echo(), "lent without echo (the positive half)");
        let mut client = Command::new("/bin/sh")
            .args(["-c", "exec sleep 30"])
            .spawn()
            .unwrap();
        let client_pid = client.id() as libc::pid_t;
        // Kills what is still running by pid when the test panics; each pid is taken out once it is reaped.
        let mut running = Running(vec![client_pid]);
        let mut hold = [-1, -1];
        // SAFETY: `pipe` writes the two descriptors.
        assert_eq!(unsafe { libc::pipe(hold.as_mut_ptr()) }, 0);
        close_on_exec(&hold);
        crate::tui::FOUND_HERE.with(|here| here.set(Some(Some(found))));
        // SAFETY: the forked children call only async-signal-safe functions, `start` (a fork and a few reads) and
        // `_exit`, and never return into the test.
        let leader = unsafe { libc::fork() };
        assert!(leader >= 0, "fork failed");
        running.0.push(leader);
        if leader == 0 {
            // SAFETY: as above.
            unsafe {
                libc::close(hold[1]);
                libc::setsid();
                libc::ioctl(slave, libc::TIOCSCTTY as _, 0);
                libc::dup2(slave, 0);
                let app = libc::fork();
                if app == 0 {
                    // The app: starts the guard of the client, then ends without ending the guard.
                    let guard = ClientGuard::start(client_pid, 0, false);
                    std::mem::forget(guard);
                    libc::_exit(0);
                }
                let mut status = 0;
                libc::waitpid(app, &mut status, 0);
                // Held until the test has looked: the terminal is this session's, and its leader's end takes it.
                let mut byte = 0u8;
                libc::read(hold[0], std::ptr::addr_of_mut!(byte).cast(), 1);
                libc::_exit(0);
            }
        }
        // SAFETY: closing the read end this process has no use for.
        unsafe { libc::close(hold[0]) };
        // The guard sees its parent gone, hangs the client up (the test reaps it) and puts the modes back.
        let ended = client.wait().unwrap();
        running.reaped(client_pid);
        let until = Instant::now() + Duration::from_secs(10);
        while !echo() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        let back = echo();
        // SAFETY: closing the write end ends the leader's wait, and the leader this test forked is killed by pid
        // before it is waited for, so that no descriptor another process holds can keep the wait going; the pty.
        unsafe {
            libc::close(hold[1]);
            libc::kill(leader, libc::SIGKILL);
            let mut status = 0;
            libc::waitpid(leader, &mut status, 0);
            libc::close(master);
            libc::close(slave);
        }
        running.reaped(leader);
        crate::tui::FOUND_HERE.with(|here| here.set(None));
        assert!(!ended.success(), "the client was not hung up: {ended:?}");
        assert!(back, "the guard did not put the found modes back");
    }

    /// The cooked modes are set again on a terminal an ssh left raw: ICANON, ECHO, OPOST and ICRNL, which a shell
    /// needs, come back. The terminal is a pty of the test's own; the app's call passes standard input.
    #[test]
    fn the_modes_an_ssh_left_raw_are_put_back_cooked() {
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: `openpty` writes the two descriptors; the nulls are its defaults.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(opened, 0, "no pseudo terminal");
        close_on_exec(&[master, slave]);
        /// Closes the two descriptors when the test ends, by a failed assert as well.
        struct Closing([libc::c_int; 2]);
        impl Drop for Closing {
            fn drop(&mut self) {
                for fd in self.0 {
                    // SAFETY: a descriptor `openpty` made for this test, closed once.
                    unsafe { libc::close(fd) };
                }
            }
        }
        let _closing = Closing([master, slave]);
        let cooked_flags = |modes: &libc::termios| {
            (
                modes.c_lflag & (libc::ICANON | libc::ECHO),
                modes.c_oflag & libc::OPOST,
                modes.c_iflag & libc::ICRNL,
            )
        };
        // SAFETY: `tcgetattr`, `cfmakeraw` and `tcsetattr` on the slave just made and a `termios` of ours.
        let (saved, raw) = unsafe {
            let mut saved: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(slave, &mut saved), 0, "no modes to read");
            let mut raw = saved;
            libc::cfmakeraw(&mut raw);
            assert_eq!(libc::tcsetattr(slave, libc::TCSANOW, &raw), 0);
            (saved, raw)
        };
        let read_back = || {
            // SAFETY: as above.
            unsafe {
                let mut modes: libc::termios = std::mem::zeroed();
                assert_eq!(libc::tcgetattr(slave, &mut modes), 0);
                modes
            }
        };
        // The positive half: the terminal reads raw before the call, and the saved modes were cooked.
        assert_eq!(
            cooked_flags(&read_back()),
            (0, 0, 0),
            "the terminal is not raw before the call"
        );
        assert_eq!(cooked_flags(&raw), (0, 0, 0));
        assert_eq!(
            cooked_flags(&saved),
            (libc::ICANON | libc::ECHO, libc::OPOST, libc::ICRNL),
            "the saved modes are not cooked"
        );
        put_back_modes(slave, &saved);
        assert_eq!(
            cooked_flags(&read_back()),
            (libc::ICANON | libc::ECHO, libc::OPOST, libc::ICRNL),
            "the cooked modes are not back"
        );
    }

    /// A feed whose supervisor is gone lends the screen and runs the attach, and never takes the screen back
    /// (nor waits for the left line, nor drops what was typed): the client was told to end and is gone.
    #[test]
    fn going_in_with_the_supervisor_gone_never_takes_the_screen_back() {
        struct Logging(std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>);
        impl Lending for Logging {
            fn away(&mut self) {
                self.0.borrow_mut().push("screen_away");
            }
            fn back(&mut self) -> anyhow::Result<()> {
                self.0.borrow_mut().push("screen_back");
                Ok(())
            }
            fn drain(&mut self) {
                self.0.borrow_mut().push("drain");
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("attach.pid");
        let script = dir.path().join("tmux");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n[ \"$1\" = -u ] && shift\ncase \"$1\" in\n  has-session) exit 0 ;;\n  display-message) echo '$3' ;;\n  attach-session) echo $$ > '{}'; exec /bin/sleep 30 ;;\nesac\nexit 0\n",
                pid_file.display()
            ),
        )
        .unwrap();
        crate::test_exec::make_executable(&script);
        let tmux = Tmux {
            bin: script,
            socket: None,
        };
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let theme = theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme;
        let mut app = App::new(&cfg, theme, String::new(), Snapshot::default());
        let mut feed = feed_over(&tmux, &cfg, &paths);
        feed.record.record.supervisor = std::process::id();
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let started = Instant::now();
        let went = feed.go_in(
            &mut app,
            &mut Logging(log.clone()),
            actions::Landing {
                target: "$3".into(),
                pane: Some("%1".into()),
                note: None,
            },
        );
        let took = started.elapsed();
        // The client is told to end at the wait's first look, which can come before its shell has written its
        // pid (it is then gone before it ran a line): when it did write it, it is ended and reaped by now, and
        // is killed here if the wait did not end it. The lending is the positive half: `screen_away` is in the
        // log, so the attach was run through `lend_through` (its script is the one that just answered
        // `has-session`), and `go_in` came back well before the client's 30 s.
        let attached: Option<libc::pid_t> = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.trim().parse().ok());
        let _guard = KillOnDrop(attached.unwrap_or(0));
        assert!(went.is_ok(), "go_in gave {went:?}");
        assert_eq!(*log.borrow(), ["screen_away"], "what lending did");
        // Well before the client's 30 s, with room for a loaded machine (3 s was seen at load 22).
        assert!(took < Duration::from_secs(10), "going in took {took:?}");
        if let Some(attached) = attached {
            wait_until_not_running(attached, "the client was not ended");
        }
    }

    // ------------------------------------------------------------------ the walk said to the machines

    fn stops(of: &[&str]) -> Vec<String> {
        of.iter().map(|id| id.to_string()).collect()
    }

    /// The walk is said when it changed, written again for this Mac's file when it is old, and otherwise left.
    #[test]
    fn the_walk_is_due_on_a_change_and_not_on_every_tick() {
        let now = Instant::now();
        let said = (stops(&["%7", "studio:%16"]), now);
        let same = stops(&["%7", "studio:%16"]);
        assert_eq!(
            walk_due(None, &same, now),
            WalkDue::Send,
            "nothing said yet"
        );
        assert_eq!(
            walk_due(Some(&said), &same, now + Duration::from_millis(500)),
            WalkDue::Nothing,
            "a tick later and unchanged"
        );
        assert_eq!(
            walk_due(
                Some(&said),
                &stops(&["%7"]),
                now + Duration::from_millis(500)
            ),
            WalkDue::Send,
            "changed"
        );
        assert_eq!(
            walk_due(Some(&said), &same, now + WALK_FILE_EVERY),
            WalkDue::File,
            "unchanged but the file is old: written again, not said again"
        );
    }

    fn two_machines() -> Vec<Machine> {
        ["studio", "pi"]
            .iter()
            .map(|name| Machine {
                name: name.to_string(),
                ssh: name.to_string(),
                taw: None,
            })
            .collect()
    }

    /// A feed that holds `machines` and starts no connection (a follower never connects before its first poll).
    fn feed_with<'a>(
        tmux: &'a Tmux,
        cfg: &'a Config,
        paths: &'a Paths,
        machines: Vec<Machine>,
    ) -> Feed<'a> {
        let mut feed = feed_over(tmux, cfg, paths);
        feed.hub = Machines::follow(conn_ctx(paths, ""), machines.clone());
        feed.machines = machines;
        feed
    }

    #[test]
    fn the_feed_says_the_walk_to_each_machine_and_writes_this_macs_file_on_a_change_only() {
        use crate::cli::test_support::{Stub, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, _) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let mut feed = feed_with(&tmux, &cfg, &paths, two_machines());
        let holder = feed.record.holder().to_string();
        let walk_file = files::walk_path(&paths, &holder).unwrap();
        let mut snap = snapshot();
        let first = walk::stops(&snap);
        assert_eq!(
            first,
            ["%231", "%341"],
            "the sample world's agents that need you"
        );

        let t0 = Instant::now();
        feed.say_walk(&snap, t0);
        for (at, name) in ["studio", "pi"].iter().enumerate() {
            let said = feed.hub.walk_said(at).expect("the walk was said");
            assert_eq!((said.you.as_str(), &said.stops), (*name, &first));
        }
        let file = files::read_walk(&paths, &holder).expect("this Mac's walk file");
        assert_eq!((file.you.as_str(), &file.stops), ("", &first));
        assert_eq!(
            file.holder,
            feed.record.holder(),
            "the app's own holder is in its file"
        );

        // The same walk a tick later: nothing is written. The file is taken away first, so that a write shows.
        std::fs::remove_file(&walk_file).unwrap();
        feed.say_walk(&snap, t0 + Duration::from_millis(500));
        assert!(
            files::read_walk(&paths, &holder).is_none(),
            "an unchanged walk is not written again"
        );

        // The positive halves: an unchanged walk whose file is old is written again, and a change is said and written.
        feed.say_walk(&snap, t0 + WALK_FILE_EVERY);
        assert_eq!(files::read_walk(&paths, &holder).unwrap().stops, first);
        snap.agents.retain(|agent| agent.pane_id != "%231");
        feed.say_walk(&snap, t0 + WALK_FILE_EVERY + Duration::from_millis(500));
        assert_eq!(files::read_walk(&paths, &holder).unwrap().stops, ["%341"]);
        assert_eq!(feed.hub.walk_said(1).unwrap().stops, ["%341"]);
    }

    /// When this Mac's server comes up the connections are made again, and they have heard no walk: the same walk is
    /// said again (to the new hub, and this Mac's file is written again with it). Without a replacement the same
    /// walk is not said again (the positive half is the replacement).
    #[test]
    fn a_walk_is_said_again_to_connections_made_after_the_server_came_up() {
        use crate::cli::test_support::{Stub, stub_tmux};
        for replaced in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (tmux, _) = stub_tmux(dir.path(), &Stub::default());
            // The stand-in knows its server's word (`#{pid} #{start_time}`), as a running server does.
            let script = dir.path().join("tmux");
            let text = std::fs::read_to_string(&script).unwrap();
            let text = text.replace(
                "      '#{pane_id}') echo '%5' ;;",
                "      '#{pane_id}') echo '%5' ;;\n      '#{pid} #{start_time}') echo '4211 1790000000' ;;",
            );
            std::fs::write(&script, text).unwrap();
            let paths = paths_in(dir.path());
            let cfg = Config::default();
            // Another keeper holds the lock, so the hub made later follows and starts no ssh.
            let _keeper = files::take_keeper(&paths).expect("the keeper lock");
            let mut feed = feed_with(&tmux, &cfg, &paths, two_machines());
            let holder = feed.record.holder().to_string();
            let walk_file = files::walk_path(&paths, &holder).unwrap();
            if !replaced {
                feed.server = "4211 1790000000".into();
            }
            let snap = snapshot();
            let t0 = Instant::now();
            feed.say_walk(&snap, t0);
            assert!(feed.hub.walk_said(0).is_some(), "the walk was said");
            std::fs::remove_file(&walk_file).unwrap();

            feed.follow_the_server(&tmux);
            assert_eq!(
                feed.hub.walk_said(0).is_none(),
                replaced,
                "the new hub has said nothing (replaced {replaced})"
            );
            feed.say_walk(&snap, t0 + Duration::from_millis(500));

            assert_eq!(walk_file.exists(), replaced, "replaced {replaced}");
            assert!(feed.hub.walk_said(0).is_some());
        }
    }

    /// With no `[machines]` the walk costs nothing: no file, and `keep_walk` (which a client's long stay runs every
    /// 150 ms) asks this Mac's tmux nothing. The positive half is the same feed with machines, where it reads.
    #[test]
    fn with_no_machines_the_feed_says_nothing_and_writes_no_walk_file() {
        use crate::cli::test_support::{Stub, calls, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let holder = feed.record.holder().to_string();
        let walk_file = files::walk_path(&paths, &holder).unwrap();
        let before = calls(&log).len();
        feed.say_walk(&snapshot(), Instant::now());
        feed.keep_walk();
        assert_eq!(calls(&log).len(), before, "keep_walk asked tmux something");
        assert!(files::read_walk(&paths, &holder).is_none());
        assert!(!walk_file.exists());

        let dir = tempfile::tempdir().unwrap();
        let (tmux, log) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let mut feed = feed_with(&tmux, &cfg, &paths, two_machines());
        let before = calls(&log).len();
        feed.keep_walk();
        assert!(calls(&log).len() > before, "with machines it reads");
    }

    fn machine_entry(name: &str) -> crate::machine::Machine {
        crate::machine::Machine {
            name: name.to_string(),
            ssh: name.to_string(),
            taw: None,
        }
    }

    /// Writes the config file with `text` and looks twice (a change is read once it has stayed the same for a
    /// look), as two ticks do.
    fn edit_and_follow(feed: &mut Feed, app: &mut App, text: &str) {
        let file = &feed.paths.config_file;
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
        feed.follow_the_config(app);
        feed.follow_the_config(app);
    }

    /// What the feed keeps by a machine's place moves with the machine when `[machines]` is edited: an end that
    /// was announced for a machine that stays is at its new place, and one of a machine that is gone is dropped.
    #[test]
    fn the_feeds_ends_follow_their_machines_when_the_list_is_edited() {
        let dir = tempfile::tempdir().unwrap();
        let (tmux, _log) = crate::cli::test_support::stub_tmux(
            dir.path(),
            &crate::cli::test_support::Stub::default(),
        );
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let mut app = App::new(
            &cfg,
            theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme,
            String::new(),
            Snapshot::default(),
        );
        let mut feed = feed_over(&tmux, &cfg, &paths);
        let before = vec![machine_entry("a"), machine_entry("b"), machine_entry("c")];
        feed.hub = Machines::follow(conn_ctx(&paths, ""), before.clone());
        feed.machines = before;
        let left = |pane: &str| crate::machine::wire::Left {
            pane: pane.to_string(),
            ..Default::default()
        };
        feed.lefts = vec![(1, left("%b")), (2, left("%c"))];

        edit_and_follow(&mut feed, &mut app, "[machines]\nc = \"c\"\na = \"a\"\n");

        assert_eq!(
            feed.machines
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>(),
            ["c", "a"],
            "the list was taken in"
        );
        assert_eq!(
            feed.lefts
                .iter()
                .map(|(at, l)| (*at, l.pane.as_str()))
                .collect::<Vec<_>>(),
            [(0, "%c")],
            "c's end is at c's new place and b's is gone"
        );
    }

    /// A `[machines]` that cannot be told is not said again by an edit elsewhere in the file: the words are
    /// held from the start's, and a fixed file clears them.
    #[test]
    fn a_still_bad_machines_is_said_once_and_a_fixed_one_clears_the_words() {
        let dir = tempfile::tempdir().unwrap();
        let (tmux, _log) = crate::cli::test_support::stub_tmux(
            dir.path(),
            &crate::cli::test_support::Stub::default(),
        );
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        let mut app = App::new(
            &cfg,
            theme::resolve(&cfg.theme.name, &cfg.theme.custom).theme,
            String::new(),
            Snapshot::default(),
        );
        let mut feed = feed_over(&tmux, &cfg, &paths);
        edit_and_follow(&mut feed, &mut app, "[machines\n");
        let said = app.toast.take().map(|(text, _)| text);
        assert!(said.is_some(), "the doubt is said");
        assert_eq!(feed.doubted, said, "and held");
        edit_and_follow(&mut feed, &mut app, "[machines\n# a note\n");
        assert!(app.toast.is_none(), "not said again: {:?}", app.toast);
        edit_and_follow(&mut feed, &mut app, "[machines]\n");
        assert_eq!(feed.doubted, None, "a file that can be told clears it");
    }

    /// Runs `script` as a client whose standard output is a [`ClientOutput`], and reads until `enough` says the pipe
    /// holds what the script wrote (a positive wait, 20 s), with the script still alive and holding the write end.
    fn client_output_of(script: &str, enough: impl Fn(&[u8]) -> bool) -> Vec<u8> {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        let mut output = ClientOutput::on(&mut command);
        let mut child = command.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut seen = Vec::new();
        while !enough(&seen) && Instant::now() < deadline {
            seen.extend(output.taken());
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
        seen
    }

    #[test]
    fn a_clients_line_is_read_while_the_write_end_is_still_open_and_never_waited_for() {
        let seen = client_output_of("printf '[detached]\\n'; exec sleep 30", |seen| {
            !seen.is_empty()
        });
        assert_eq!(String::from_utf8_lossy(&seen), "[detached]\n");
    }

    #[test]
    fn a_clients_output_is_kept_up_to_the_cap() {
        let seen = client_output_of("head -c 10000 /dev/zero; exec sleep 30", |seen| {
            seen.len() >= CLIENT_OUTPUT_CAP
        });
        assert_eq!(seen.len(), CLIENT_OUTPUT_CAP);
    }

    /// Kills and reaps a test's client by its pid when the test ends, by a failed assert as well.
    struct Client(std::process::Child);

    impl Drop for Client {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Closes the descriptors a test made when it ends, by a failed assert as well.
    struct Closing(Vec<libc::c_int>);

    impl Drop for Closing {
        fn drop(&mut self) {
            for fd in &self.0 {
                // SAFETY: a descriptor the test made, closed once.
                unsafe { libc::close(*fd) };
            }
        }
    }

    /// How many bytes the pipe `fd` holds that nobody has read (FIONREAD).
    fn in_the_pipe(fd: RawFd) -> usize {
        let mut held: libc::c_int = 0;
        // SAFETY: `ioctl` FIONREAD on a descriptor of the test, with an int of ours to write to.
        let done = unsafe { libc::ioctl(fd, libc::FIONREAD as _, &mut held) };
        assert_eq!(done, 0, "FIONREAD failed");
        held as usize
    }

    /// The copy takes no more from the pipe than `most`, however long `within` is: a client writes 12 KiB and waits,
    /// and a copy of 4096 reads 4096 and leaves 8192 in the pipe. (The time bound is the pty test below and the stall
    /// test of the app's own loop.)
    #[test]
    fn a_copy_reads_no_more_from_the_pipe_than_its_most() {
        use std::os::fd::AsRawFd;
        let mut command = Command::new("sh");
        command.args(["-c", "head -c 12288 /dev/zero; exec sleep 30"]);
        let mut output = ClientOutput::on(&mut command);
        output.terminal_gone = true;
        let _client = Client(command.spawn().unwrap());
        let fd = output.read.as_ref().unwrap().as_raw_fd();
        // Positive wait: the pipe holds all of it (20 s).
        let deadline = Instant::now() + Duration::from_secs(20);
        while in_the_pipe(fd) < 12288 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(in_the_pipe(fd), 12288, "the client did not write it all");
        let copied = output.put_through(libc::STDOUT_FILENO, 4096, Duration::from_secs(60));
        assert_eq!(copied, 4096, "the copy read more or less than its most");
        assert_eq!(in_the_pipe(fd), 8192, "the copy took more from the pipe");
    }

    /// The master and the slave of a pty of the test's own, made raw, with the master non-blocking and both closed
    /// when the guard goes.
    fn raw_pty() -> (RawFd, RawFd, Closing) {
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: `openpty` writes the two descriptors; the nulls are its defaults.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(opened, 0, "no pseudo terminal");
        close_on_exec(&[master, slave]);
        let closing = Closing(vec![master, slave]);
        // SAFETY: `tcgetattr`, `cfmakeraw` and `tcsetattr` on the slave just made and a `termios` of ours; `fcntl` on
        // the master just made.
        unsafe {
            let mut modes: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(slave, &mut modes), 0, "no modes to read");
            libc::cfmakeraw(&mut modes);
            assert_eq!(libc::tcsetattr(slave, libc::TCSANOW, &modes), 0);
            let flags = libc::fcntl(master, libc::F_GETFL);
            assert_eq!(
                libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK),
                0
            );
        }
        (master, slave, closing)
    }

    /// Reads everything the master has now (it never waits).
    fn read_master(master: RawFd, into: &mut Vec<u8>) {
        loop {
            let mut buf = [0u8; 4096];
            // SAFETY: `read` into a buffer that is alive, from the master of the test's pty.
            let n = unsafe { libc::read(master, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                return;
            }
            into.extend_from_slice(&buf[..n as usize]);
        }
    }

    /// A terminal that takes nothing (its output paused with Ctrl-S, which `tcflow(TCOOFF)` is) holds the copy for no
    /// longer than its time, keeps what it could not write and reads no more from the pipe; once the terminal
    /// takes output again, later copies deliver every byte, once and in order.
    #[test]
    fn a_terminal_that_takes_nothing_holds_the_copy_for_no_longer_than_its_time() {
        use std::os::fd::AsRawFd;
        let (master, slave, _closing) = raw_pty();
        let known: Vec<u8> = (0..65536u32).map(|i| (i % 251) as u8).collect();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("known");
        std::fs::write(&file, &known).unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", "cat \"$1\"", "sh"]).arg(&file);
        let output = ClientOutput::on(&mut command);
        let _client = Client(command.spawn().unwrap());
        let pipe = output.read.as_ref().unwrap().as_raw_fd();
        // Positive wait: the pipe has something in it (20 s).
        let mut fds = libc::pollfd {
            fd: pipe,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd of a descriptor `output` owns.
        assert!(
            unsafe { libc::poll(&mut fds, 1, 20_000) } > 0,
            "the client wrote nothing"
        );

        let within = Duration::from_millis(500);
        // SAFETY: `tcflow` on the slave just made.
        assert_eq!(unsafe { libc::tcflow(slave, libc::TCOOFF) }, 0);
        let (done, took) = std::sync::mpsc::channel();
        let copy = std::thread::spawn(move || {
            let mut output = output;
            let started = Instant::now();
            let copied = output.put_through(slave, usize::MAX, within);
            let _ = done.send((started.elapsed(), copied));
            output
        });
        let mut delivered = Vec::new();
        let took = match took.recv_timeout(within + Duration::from_millis(200)) {
            Ok(took) => took,
            Err(_) => {
                // Output is resumed and the master read, so that the thread ends before this fails.
                // SAFETY: `tcflow` on the slave just made.
                unsafe { libc::tcflow(slave, libc::TCOON) };
                let until = Instant::now() + Duration::from_secs(10);
                while !copy.is_finished() && Instant::now() < until {
                    read_master(master, &mut delivered);
                    std::thread::sleep(Duration::from_millis(10));
                }
                panic!(
                    "the copy was held by a terminal that takes nothing, for more than {within:?} and 200 ms"
                );
            }
        };
        let mut output = copy.join().unwrap();
        assert!(
            took.0 < within + Duration::from_millis(200),
            "the copy took {:?}",
            took.0
        );
        assert!(
            !output.tail.is_empty(),
            "what the terminal did not take was not kept"
        );
        assert!(
            in_the_pipe(pipe) > 0,
            "the copy read the whole pipe, with a tail unwritten"
        );
        assert!(took.1 < known.len(), "the copy read it all");

        // SAFETY: `tcflow` on the slave just made.
        assert_eq!(unsafe { libc::tcflow(slave, libc::TCOON) }, 0);
        let until = Instant::now() + Duration::from_secs(30);
        read_master(master, &mut delivered);
        while delivered.len() < known.len() && Instant::now() < until {
            output.put_through(slave, usize::MAX, Duration::from_millis(20));
            read_master(master, &mut delivered);
        }
        assert_eq!(delivered.len(), known.len(), "not every byte was delivered");
        assert!(
            delivered == known,
            "the bytes were not delivered in order, once"
        );
        // Nothing more is to come, and nothing is left unwritten.
        output.put_through(slave, usize::MAX, Duration::from_millis(20));
        read_master(master, &mut delivered);
        assert_eq!(
            delivered.len(),
            known.len(),
            "more than was written arrived"
        );
        assert!(output.tail.is_empty());
    }

    /// How a write that failed is taken: `EAGAIN` and `EWOULDBLOCK` are not now (the tail stays and the terminal is
    /// not given up: the program that shares the descriptor may have made it non-blocking), `EINTR` is for another
    /// try, `EIO` is a terminal that has gone.
    #[test]
    fn a_write_that_would_block_keeps_the_tail_and_one_that_failed_ends_the_terminal() {
        let output_with_a_tail = || ClientOutput {
            tail: b"abc".to_vec(),
            ..ClientOutput::over(None)
        };
        for errno in [libc::EAGAIN, libc::EWOULDBLOCK] {
            let mut output = output_with_a_tail();
            let wrote = output.took(Err(std::io::Error::from_raw_os_error(errno)));
            assert_eq!(wrote, Wrote::NotNow, "errno {errno}");
            assert!(!output.terminal_gone, "errno {errno} ended the terminal");
            assert_eq!(output.tail, b"abc", "errno {errno} lost the tail");
        }
        let mut output = output_with_a_tail();
        let wrote = output.took(Err(std::io::Error::from_raw_os_error(libc::EINTR)));
        assert_eq!(wrote, Wrote::Again);
        assert!(!output.terminal_gone);
        assert_eq!(output.tail, b"abc");
        let mut output = output_with_a_tail();
        assert_eq!(output.took(Ok(2)), Wrote::Again);
        assert_eq!(output.tail, b"c", "the bytes written were left in the tail");
        let mut output = output_with_a_tail();
        let wrote = output.took(Err(std::io::Error::from_raw_os_error(libc::EIO)));
        assert_eq!(wrote, Wrote::Gone);
        assert!(output.terminal_gone, "EIO did not end the terminal");
        assert!(output.tail.is_empty());
    }

    /// Copies exactly `bytes` from the pipe, one read bounded to what is still missing at a time. Bounded by 20 s: a
    /// client that writes less panics with what was read (a part may wait in `held`) instead of spinning.
    fn put_through_exactly(output: &mut ClientOutput, terminal: RawFd, bytes: usize) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut got = 0;
        while got < bytes {
            assert!(
                Instant::now() < deadline,
                "the client wrote {got} of {bytes} bytes in 20 s (held {:?}, queued {:?})",
                String::from_utf8_lossy(&output.held),
                String::from_utf8_lossy(&output.tail)
            );
            got += output.put_through(terminal, bytes - got, Duration::from_millis(200));
        }
    }

    /// What the copy delivered to a pty's master, and how it went.
    struct Copied {
        delivered: Vec<u8>,
        /// The looks made while the client ran.
        looks: usize,
        /// Whether a line waited at the end of some look.
        held_at_a_look: bool,
        /// The number of the earliest look (counted from 1) at whose end a line waited: the looks
        /// before it waited for the client to write, which a busy machine can make take any number of
        /// looks.
        held_from: Option<usize>,
        /// Whether the client ended (and the last copy was made) before the deadline.
        ended: bool,
    }

    /// Runs `script` as a client whose standard output is a [`ClientOutput`] copied to a pty of the test's own the way
    /// the app's wait does: a look while the client runs (`until` says when to stop looking at a client that does not
    /// end), the last copy once it has ended. Bounded by 20 s.
    fn copied_through_a_pty(script: &str, until: impl Fn(&[u8]) -> bool) -> Copied {
        let (master, slave, _closing) = raw_pty();
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        let mut output = ClientOutput::on(&mut command);
        let mut client = Client(command.spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut copied = Copied {
            delivered: Vec::new(),
            looks: 0,
            held_at_a_look: false,
            held_from: None,
            ended: false,
        };
        while Instant::now() < deadline {
            if let Ok(Some(_)) = client.0.try_wait() {
                output.finish(slave, false);
                read_master(master, &mut copied.delivered);
                copied.ended = true;
                break;
            }
            output.look(slave, WAIT_LOOK, Instant::now());
            copied.looks += 1;
            copied.held_at_a_look |= !output.held.is_empty();
            if copied.held_from.is_none() && !output.held.is_empty() {
                copied.held_from = Some(copied.looks);
            }
            read_master(master, &mut copied.delivered);
            if until(&copied.delivered) {
                break;
            }
        }
        copied
    }

    /// A look at a client whose output has hung up with nothing in it comes back after a few milliseconds, not after
    /// the whole wait it was given and not at once, so the wait looks for the client's end again in steps. The wait given is 5 s, and
    /// the look must be back within half of it: a bound far from both the few milliseconds and the whole wait.
    #[test]
    fn a_look_at_a_client_whose_output_hung_up_is_not_a_whole_look_long() {
        let (_master, slave, _closing) = raw_pty();
        let mut command = Command::new("sh");
        command.args(["-c", "exec >&-; sleep 20"]);
        let mut output = ClientOutput::on(&mut command);
        let client = Client(command.spawn().unwrap());
        // The command holds the pipe's write end until it is dropped, as the app's attach drops it.
        drop(command);
        // The positive half: the pipe has hung up (the client closed it) while the client runs.
        let hung_up = wait_until_hung_up(&output);
        assert!(hung_up, "the pipe never hung up");
        let wait = Duration::from_secs(5);
        let began = Instant::now();
        output.look(slave, wait, Instant::now());
        let took = began.elapsed();
        drop(client);
        assert!(
            took < wait / 2,
            "a look at a hung-up client took {took:?} of the {wait:?} it was given"
        );
        // Not at once either: where a hung-up pipe polls as readable (macOS) a look that came back at once would
        // make the wait a spin.
        assert!(
            took >= HANGUP_STEP,
            "a look at a hung-up client came back at once ({took:?}), which spins the wait"
        );
    }

    /// A client that keeps running with its output hung up (a program run in its place) is looked at once a look, not
    /// every few milliseconds for as long as it lives: looks at it go on in steps only while the hang-up is younger
    /// than one look, and then a look takes the whole wait again.
    #[test]
    fn once_the_hang_up_is_a_look_old_a_look_takes_the_whole_wait_again() {
        let (_master, slave, _closing) = raw_pty();
        let mut command = Command::new("sh");
        command.args(["-c", "exec >&-; sleep 20"]);
        let mut output = ClientOutput::on(&mut command);
        let client = Client(command.spawn().unwrap());
        drop(command);
        assert!(wait_until_hung_up(&output), "the pipe never hung up");
        let wait = Duration::from_millis(600);
        // Looks go on, a few milliseconds each, until the hang-up has lasted a look (the first one began it).
        let first = Instant::now();
        let mut steps = 0;
        while first.elapsed() < WAIT_LOOK + Duration::from_millis(50) {
            output.look(slave, wait, Instant::now());
            steps += 1;
        }
        assert!(
            steps >= 2,
            "the looks of the first look were not in steps ({steps})"
        );
        let began = Instant::now();
        output.look(slave, wait, Instant::now());
        let took = began.elapsed();
        drop(client);
        assert!(
            took >= wait / 2,
            "a look at a client hung up for longer than a look took {took:?} of the {wait:?} it was given"
        );
    }

    #[test]
    fn the_nap_after_a_hang_up_is_a_step_while_it_is_young_and_the_whole_wait_after_a_look() {
        let wait = Duration::from_millis(400);
        assert_eq!(hung_up_nap(Duration::ZERO, wait), HANGUP_STEP);
        assert_eq!(hung_up_nap(WAIT_LOOK / 2, wait), HANGUP_STEP);
        assert_eq!(hung_up_nap(WAIT_LOOK, wait), wait);
        assert_eq!(hung_up_nap(WAIT_LOOK * 10, wait), wait);
        // A wait shorter than a step stays as short.
        assert_eq!(
            hung_up_nap(Duration::ZERO, Duration::from_millis(1)),
            Duration::from_millis(1)
        );
    }

    /// Waits (20 s) until the read end of `output`'s pipe polls as hung up.
    fn wait_until_hung_up(output: &ClientOutput) -> bool {
        use std::os::fd::AsRawFd;
        let fd = output.read.as_ref().unwrap().as_raw_fd();
        let until = Instant::now() + Duration::from_secs(20);
        while Instant::now() < until {
            let mut fds = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one pollfd of a descriptor `output` owns, polled without a wait.
            unsafe { libc::poll(&mut fds, 1, 0) };
            if fds.revents & libc::POLLHUP != 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn tmuxs_exit_line_is_not_copied_when_the_client_ends_with_it() {
        let copied = copied_through_a_pty("printf '[detached (from session x)]\\n'", |_| false);
        assert!(copied.ended, "the client never ended");
        assert_eq!(
            String::from_utf8_lossy(&copied.delivered),
            "",
            "the exit line reached the terminal"
        );
    }

    #[test]
    fn a_bracketed_line_with_more_after_it_is_a_programs_and_is_copied() {
        let copied = copied_through_a_pty("printf '[note]\\nmore\\n'", |_| false);
        assert!(copied.ended, "the client never ended");
        assert_eq!(String::from_utf8_lossy(&copied.delivered), "[note]\nmore\n");
        // The same when the first line is followed, after a pause the client spends running, by the second: the
        // first is let go at a look during the pause, then the second follows, each once and in order.
        let let_go = std::cell::Cell::new(false);
        let copied = copied_through_a_pty(
            "printf '[exited]\\n'; sleep 1; printf 'more\\n'; exec sleep 30",
            |seen| {
                if seen == b"[exited]\n" {
                    let_go.set(true);
                }
                seen == b"[exited]\nmore\n"
            },
        );
        assert_eq!(
            String::from_utf8_lossy(&copied.delivered),
            "[exited]\nmore\n"
        );
        assert!(
            let_go.get(),
            "the first line did not arrive during the pause"
        );
    }

    #[test]
    fn a_bracketed_line_that_stays_while_the_client_runs_arrives_within_two_looks() {
        let copied = copied_through_a_pty("printf '[exited]\\n'; exec sleep 30", |seen| {
            seen == b"[exited]\n"
        });
        assert_eq!(
            String::from_utf8_lossy(&copied.delivered),
            "[exited]\n",
            "the line never arrived"
        );
        assert!(
            copied.held_at_a_look,
            "the line was not held at all (it is tmux's until it stays)"
        );
        // Counted from the look that read and held the line, not from the opening one: under load the shell can take
        // several looks to start and write it.
        let held = copied.held_from.expect("the line was not held at all");
        assert!(
            copied.looks - held <= 2,
            "the line took {} looks to arrive after look {held}, which held it",
            copied.looks - held
        );
    }

    #[test]
    fn text_before_the_exit_line_arrives_and_the_exit_line_does_not() {
        let copied = copied_through_a_pty("printf 'text\\n[exited]\\n'", |_| false);
        assert!(copied.ended, "the client never ended");
        assert_eq!(String::from_utf8_lossy(&copied.delivered), "text\n");
        // A marker with no newline before it (a lock command's) does not make the line a part of a longer one.
        let copied = copied_through_a_pty(
            "printf MARK; sleep 0.2; printf '[detached (from session x)]\\n'",
            |_| false,
        );
        assert!(copied.ended, "the client never ended");
        assert_eq!(String::from_utf8_lossy(&copied.delivered), "MARK");
    }

    #[test]
    fn a_bracketed_part_with_no_newline_is_never_held() {
        let copied = copied_through_a_pty("printf '[=====]\\r'; exec sleep 30", |seen| {
            seen == b"[=====]\r"
        });
        assert_eq!(
            String::from_utf8_lossy(&copied.delivered),
            "[=====]\r",
            "the progress bar never arrived"
        );
        assert!(!copied.held_at_a_look, "a part with no newline was held");
    }

    #[test]
    fn the_exit_line_after_a_marker_in_the_same_read_is_held() {
        // A marker with no newline and tmux's exit line in one read (a lock command's marker, a paused terminal).
        let copied = copied_through_a_pty("printf 'MARK[detached (from session x)]\\n'", |_| false);
        assert!(copied.ended, "the client never ended");
        assert_eq!(
            String::from_utf8_lossy(&copied.delivered),
            "MARK",
            "the exit line reached the terminal, or the marker did not"
        );
    }

    #[test]
    fn an_exit_line_cut_in_two_by_a_read_bound_is_held() {
        let (master, slave, _closing) = raw_pty();
        let mut command = Command::new("sh");
        command.args(["-c", "printf '[detached (from session x)]\\n'"]);
        let mut output = ClientOutput::on(&mut command);
        let mut client = Client(command.spawn().unwrap());
        client.0.wait().unwrap();
        // Ten bytes a read: the line comes in four parts.
        let mut reads = 0;
        while output.put_through(slave, 10, Duration::from_secs(5)) > 0 {
            reads += 1;
        }
        assert!(reads >= 3, "the line was not cut ({reads} reads)");
        output.finish(slave, false);
        let mut delivered = Vec::new();
        read_master(master, &mut delivered);
        assert_eq!(
            String::from_utf8_lossy(&delivered),
            "",
            "a part of the exit line reached the terminal"
        );
    }

    #[test]
    fn an_exit_line_cut_between_its_bracket_and_its_newline_is_held() {
        let (master, slave, _closing) = raw_pty();
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "printf '[detached (from session x)]'; sleep 0.3; printf '\\n'",
        ]);
        let mut output = ClientOutput::on(&mut command);
        let mut client = Client(command.spawn().unwrap());
        // One read ends exactly at the `]`; the newline comes in the next.
        let line = "[detached (from session x)]";
        put_through_exactly(&mut output, slave, line.len());
        assert_eq!(
            output.held,
            line.as_bytes(),
            "the line up to its bracket was not held"
        );
        let mut delivered = Vec::new();
        read_master(master, &mut delivered);
        assert_eq!(
            String::from_utf8_lossy(&delivered),
            "",
            "the line showed before its newline"
        );
        client.0.wait().unwrap();
        while output.put_through(slave, 8192, Duration::from_secs(5)) > 0 {}
        output.finish(slave, false);
        read_master(master, &mut delivered);
        assert_eq!(
            String::from_utf8_lossy(&delivered),
            "",
            "a part of the exit line reached the terminal"
        );
    }

    #[test]
    fn a_prompt_that_ends_in_brackets_is_not_tmuxs_exit_line_and_shows_at_once() {
        let copied = copied_through_a_pty("printf 'Overwrite? [y/N]'; exec sleep 30", |seen| {
            seen == b"Overwrite? [y/N]"
        });
        assert_eq!(
            String::from_utf8_lossy(&copied.delivered),
            "Overwrite? [y/N]",
            "the prompt never arrived"
        );
        assert!(!copied.held_at_a_look, "the prompt was held");
        let copied = copied_through_a_pty("printf '[ok]\\n'", |_| false);
        assert!(copied.ended, "the client never ended");
        assert_eq!(
            String::from_utf8_lossy(&copied.delivered),
            "[ok]\n",
            "a program's own [ok] did not arrive"
        );
    }

    #[test]
    fn a_prompt_with_brackets_and_a_progress_bar_show_at_once() {
        let copied = copied_through_a_pty("printf 'Enter [1-3]: '; exec sleep 30", |seen| {
            seen == b"Enter [1-3]: "
        });
        assert_eq!(
            String::from_utf8_lossy(&copied.delivered),
            "Enter [1-3]: ",
            "the prompt never arrived"
        );
        assert!(!copied.held_at_a_look, "the prompt was held");
        let copied = copied_through_a_pty("printf '[#####   ]\\r'; exec sleep 30", |seen| {
            seen == b"[#####   ]\r"
        });
        assert_eq!(
            String::from_utf8_lossy(&copied.delivered),
            "[#####   ]\r",
            "the progress bar never arrived"
        );
        assert!(!copied.held_at_a_look, "the progress bar was held");
    }

    #[test]
    fn what_is_held_is_the_end_that_is_tmuxs_exit_line_or_its_start() {
        fn held(data: &[u8]) -> &[u8] {
            &data[exit_line_start(None, data)..]
        }
        let cases: &[(&[u8], &[u8])] = &[
            (
                b"[detached (from session x)]\n",
                b"[detached (from session x)]\n",
            ),
            (b"MARK[detached]\n", b"[detached]\n"),
            (b"text\n[exited]\n", b"[exited]\n"),
            (b"[detached (from ses", b"[detached (from ses"),
            (b"text [", b"["),
            (b"[detached]", b"[detached]"),
            (b"MARK[exited]", b"[exited]"),
            (b"[detached and SIGHUP]\n", b"[detached and SIGHUP]\n"),
            (
                b"[detached and SIGHUP (from session s)]\n",
                b"[detached and SIGHUP (from session s)]\n",
            ),
            (b"[lost tty]\n", b"[lost tty]\n"),
            (b"[terminated]", b"[terminated]"),
            (
                b"[server exited unexpectedly]\n",
                b"[server exited unexpectedly]\n",
            ),
            (b"[server exited]\n", b"[server exited]\n"),
            (b"[unknown reason]\n", b"[unknown reason]\n"),
            (b"[exi", b"[exi"),
            (b"[exited]\n[exi", b"[exi"),
            // A session whose name has brackets or the start of the line in it: held whole, from the earliest `[`.
            (
                b"[detached (from session a[1])]\n",
                b"[detached (from session a[1])]\n",
            ),
            (
                b"[detached (from session a[1])]",
                b"[detached (from session a[1])]",
            ),
            (
                b"[detached (from session a[1",
                b"[detached (from session a[1",
            ),
            (
                b"[detached (from session x [detached)]\n",
                b"[detached (from session x [detached)]\n",
            ),
            (b"x [detached", b"[detached"),
            (b"[a[exited]\n", b"[exited]\n"),
            // A name cut at 255 bytes ends without its `)`.
            (
                b"[detached (from session abc]\n",
                b"[detached (from session abc]\n",
            ),
            // Not tmux's: a program's own brackets, escape sequences, bars and prompts.
            (b"[ok]", b""),
            (b"[ok]\n", b""),
            (b"[waiting]\n", b""),
            (b"[a]\nmore\n", b""),
            (b"[exited]\nmore", b""),
            (b"[exited]x\n", b""),
            (b"[detached (from session a\nb)]\n", b""),
            (b"[#####   ]\r", b""),
            (b"[###\r", b""),
            (b"Enter [1-3]: ", b""),
            (b"[a] b\n", b""),
            (b"[a]\r\n", b""),
            (b"done\x1b[0m", b""),
            (b"x\x1b[?1l\x1b>", b""),
            (b"\x1b[exited]\n", b""),
            (b"no brackets\n", b""),
            (b"", b""),
        ];
        for (data, want) in cases {
            assert_eq!(
                String::from_utf8_lossy(held(data)),
                String::from_utf8_lossy(want),
                "data {:?}",
                String::from_utf8_lossy(data)
            );
        }
        // A `[` right after an ESC queued by an earlier read is an escape sequence's too.
        assert_eq!(exit_line_start(Some(0x1b), b"[0m"), 3);
        assert_eq!(exit_line_start(Some(b'x'), b"[exi"), 0);
        // Longer than the cap: not held, finished or not.
        let long = format!("[{}]\n", "x".repeat(EXIT_LINE_BYTES));
        assert_eq!(held(long.as_bytes()), b"");
        let long = format!("[detached (from session {}", "x".repeat(EXIT_LINE_BYTES));
        assert_eq!(held(long.as_bytes()), b"");
    }

    #[test]
    fn a_program_that_ends_on_an_escape_sequence_has_every_byte_arrive() {
        for (script, want) in [
            ("printf 'done\\033[0m'", "done\x1b[0m"),
            ("printf 'x\\033[?1l\\033>'", "x\x1b[?1l\x1b>"),
            (
                "printf '\\033[31mfailed\\033[0m\\n'",
                "\x1b[31mfailed\x1b[0m\n",
            ),
            // Escape sequences whose letter starts one of tmux's messages (`d`, `e`, `l`, `s`, `t`, `u`).
            ("printf 'a\\033[s'", "a\x1b[s"),
            ("printf 'a\\033[u'", "a\x1b[u"),
            ("printf 'a\\033[d\\033[e'", "a\x1b[d\x1b[e"),
        ] {
            let copied = copied_through_a_pty(script, |_| false);
            assert!(copied.ended, "the client never ended");
            assert_eq!(
                String::from_utf8_lossy(&copied.delivered),
                want,
                "script {script}: bytes were lost"
            );
        }
        // ESC and `[` in two reads.
        let mut output = ClientOutput::over(None);
        output.take_in(b"x\x1b");
        output.take_in(b"[0m");
        assert!(output.held.is_empty(), "the escape sequence was held");
        assert_eq!(output.tail, b"x\x1b[0m");
    }

    #[test]
    fn an_exit_line_of_a_session_with_brackets_in_its_name_is_held_whole() {
        for name in ["a[1]", "x [detached"] {
            let script = format!("printf '[detached (from session {name})]\\n'");
            let copied = copied_through_a_pty(&script, |_| false);
            assert!(copied.ended, "the client never ended");
            assert_eq!(
                String::from_utf8_lossy(&copied.delivered),
                "",
                "a part of the exit line of session {name} reached the terminal"
            );
        }
    }

    /// A read bound can cut the line inside a name that has a `[` in it, where a later `[` also starts something that
    /// could be the line: the part held starts at the earliest.
    #[test]
    fn an_exit_line_cut_inside_a_name_with_brackets_is_held_from_its_first_bracket() {
        for name in ["a[1]", "x [detached", "a [exited]", "a [exi"] {
            let line = format!("[detached (from session {name})]\n");
            let cut = line.find(name).unwrap() + name.len();
            let mut output = ClientOutput::over(None);
            output.take_in(&line.as_bytes()[..cut]);
            assert_eq!(output.held, &line.as_bytes()[..cut], "name {name}");
            assert!(output.tail.is_empty(), "name {name}: a part was queued");
            output.take_in(&line.as_bytes()[cut..]);
            assert_eq!(output.held, line.as_bytes(), "name {name}");
            assert!(output.tail.is_empty(), "name {name}: a part was queued");
        }
    }

    #[test]
    fn a_bare_open_bracket_cut_short_that_stays_arrives_within_two_looks() {
        let copied = copied_through_a_pty("printf '[exi'; exec sleep 30", |seen| seen == b"[exi");
        assert_eq!(
            String::from_utf8_lossy(&copied.delivered),
            "[exi",
            "the part never arrived"
        );
        assert!(copied.held_at_a_look, "the part was not held at all");
        // Counted from the look that read and held the part, not from the opening one: under load the shell can take
        // several looks to start and write it.
        let held = copied.held_from.expect("the part was not held at all");
        assert!(
            copied.looks - held <= 2,
            "the part took {} looks to arrive after look {held}, which held it",
            copied.looks - held
        );
    }

    #[test]
    fn an_exit_line_cut_inside_its_message_is_held_and_dropped_with_the_rest() {
        let (master, slave, _closing) = raw_pty();
        let mut command = Command::new("sh");
        command.args(["-c", "printf '[exi'; sleep 0.3; printf 'ted]\\n'"]);
        let mut output = ClientOutput::on(&mut command);
        let mut client = Client(command.spawn().unwrap());
        put_through_exactly(&mut output, slave, 4);
        assert_eq!(output.held, b"[exi", "the start of the line was not held");
        client.0.wait().unwrap();
        while output.put_through(slave, 8192, Duration::from_secs(5)) > 0 {}
        output.finish(slave, false);
        let mut delivered = Vec::new();
        read_master(master, &mut delivered);
        assert_eq!(
            String::from_utf8_lossy(&delivered),
            "",
            "a part of the exit line reached the terminal"
        );
    }

    /// A part that grows from the one that waited keeps the clock of it: a program that writes a `[` and then a
    /// letter at a time is let go a look after the first read, not a look after the last.
    #[test]
    fn a_held_part_that_grows_keeps_its_clock() {
        let (master, slave, _closing) = raw_pty();
        let wait = Duration::from_millis(20);
        let mut output = ClientOutput::over(None);
        output.take_in(b"[det");
        let first = output.held_since.expect("the part was not held");
        std::thread::sleep(Duration::from_millis(5));
        output.take_in(b"ach");
        assert_eq!(output.held, b"[detach");
        assert_eq!(output.held_since, Some(first), "the clock restarted");
        output.look(slave, wait, first + wait);
        assert!(
            output.held.is_empty(),
            "a look after the first read kept it"
        );
        let mut delivered = Vec::new();
        read_master(master, &mut delivered);
        assert_eq!(String::from_utf8_lossy(&delivered), "[detach");
        // A new part that starts later (the old bytes written, a new `[` after them) has a clock of its own.
        output.take_in(b"[exi");
        let again = output.held_since.expect("the part was not held");
        std::thread::sleep(Duration::from_millis(5));
        output.take_in(b"x [exi");
        assert!(
            output.held_since > Some(again),
            "the clock of a part that starts later was the old one"
        );
    }

    /// A held line is let go only by a look whose last running `waitpid` was at least a look after the line was read:
    /// the time a look takes (or any other wait) does not count.
    #[test]
    fn a_held_line_is_let_go_only_by_a_waitpid_a_look_after_it_was_read() {
        let (master, slave, _closing) = raw_pty();
        let wait = Duration::from_millis(20);
        let mut output = ClientOutput::over(None);
        output.take_in(b"[detached (from session x)]\n");
        let read_at = output.held_since.expect("the line was not held");
        // Two looks and more go by, but the last waitpid that found the client running was 1 ms after the read.
        for _ in 0..3 {
            std::thread::sleep(wait);
            output.look(slave, wait, read_at + Duration::from_millis(1));
        }
        assert!(!output.held.is_empty(), "time alone let the line go");
        let mut delivered = Vec::new();
        read_master(master, &mut delivered);
        assert_eq!(String::from_utf8_lossy(&delivered), "");
        // A running waitpid just short of a look after the read: still held.
        output.look(slave, wait, read_at + wait - Duration::from_millis(1));
        assert!(
            !output.held.is_empty(),
            "a waitpid short of a look let it go"
        );
        // A running waitpid a look after the read lets it go.
        output.look(slave, wait, read_at + wait);
        assert!(output.held.is_empty(), "a waitpid a look later kept it");
        read_master(master, &mut delivered);
        assert_eq!(
            String::from_utf8_lossy(&delivered),
            "[detached (from session x)]\n"
        );
    }

    /// A client reaped while the app ends on a signal keeps its held line, which is written with the line above
    /// the shell's prompt; any other reap drops it.
    #[test]
    fn a_reap_on_a_signal_keeps_the_held_line_for_the_prompt() {
        let (_master, slave, _closing) = raw_pty();
        for (keep, want) in [(true, "[terminated]\n"), (false, "")] {
            let mut output = ClientOutput::over(None);
            output.take_in(b"[terminated]\n");
            output.finish(slave, keep);
            assert_eq!(
                String::from_utf8_lossy(&output.held),
                want,
                "keep_held {keep}"
            );
        }
    }

    /// The wait that reaps a client while the app is told to end keeps the client's held line (for the prompt); the
    /// reap of any other wait drops it. The client has ended and is a zombie when the wait begins, so the first
    /// `waitpid` reaps it.
    #[test]
    fn the_wait_keeps_the_held_line_when_it_reaps_on_a_signal() {
        use crate::cli::test_support::{Stub, stub_tmux};
        let dir = tempfile::tempdir().unwrap();
        let (tmux, _) = stub_tmux(dir.path(), &Stub::default());
        let paths = paths_in(dir.path());
        let cfg = Config::default();
        for (signalled, want) in [(true, "[terminated]\n"), (false, "")] {
            let mut feed = feed_over(&tmux, &cfg, &paths);
            let mut command = Command::new("sh");
            command.args(["-c", "printf '[terminated]\\n'"]);
            let mut output = ClientOutput::on(&mut command);
            // The wait under test reaps the client; the guard below never signals a reaped pid.
            #[allow(clippy::zombie_processes)]
            let child = command.spawn().unwrap();
            let pid = child.id();
            // Nothing is signalled or waited for after the wait under test reaps the client.
            let _client = KillOnDrop(pid as libc::pid_t);
            // Positive wait: the client has ended, and is not reaped (WNOWAIT).
            // SAFETY: `waitid` on a child of this test with a siginfo of its own.
            let waited = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            assert_eq!(waited, 0, "the client did not end");
            let ended = feed.wait_for_under(pid, false, Some(&mut output), || signalled);
            assert!(ended.is_ok(), "the wait ended with {ended:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.held),
                want,
                "signalled {signalled}"
            );
        }
    }

    /// A client that wrote its summary and ended between two looks has it copied by the last copy, which is made after
    /// the client is reaped: no look has read the pipe.
    #[test]
    fn what_the_client_wrote_as_it_ended_is_copied_after_the_reap() {
        let (master, slave, _closing) = raw_pty();
        let mut command = Command::new("sh");
        command.args(["-c", "printf 'synced 3 files\\n'"]);
        let mut output = ClientOutput::on(&mut command);
        let mut client = Client(command.spawn().unwrap());
        client.0.wait().unwrap();
        output.finish(slave, false);
        let mut delivered = Vec::new();
        read_master(master, &mut delivered);
        assert_eq!(String::from_utf8_lossy(&delivered), "synced 3 files\n");
    }

    /// The copy writes through a description of the terminal of its own, non-blocking, and leaves the given
    /// descriptor's flags alone; a terminal with no name (a pipe) gets the bytes through the given descriptor.
    #[test]
    fn the_copy_writes_through_a_description_of_its_own() {
        use std::os::fd::AsRawFd;
        let flags_of = |fd: RawFd| {
            // SAFETY: `fcntl` F_GETFL on a descriptor of the test.
            unsafe { libc::fcntl(fd, libc::F_GETFL) }
        };
        let (master, slave, _closing) = raw_pty();
        let before = flags_of(slave);
        assert_eq!(before & libc::O_NONBLOCK, 0, "the slave starts blocking");
        let mut command = Command::new("sh");
        command.args(["-c", "printf 'hello\\n'"]);
        let mut output = ClientOutput::on(&mut command);
        let mut client = Client(command.spawn().unwrap());
        client.0.wait().unwrap();
        output.put_through(slave, usize::MAX, Duration::from_secs(5));
        let mut delivered = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while delivered.is_empty() && Instant::now() < deadline {
            read_master(master, &mut delivered);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(delivered, b"hello\n");
        let own = output
            .own
            .as_ref()
            .expect("the terminal was not opened by its name");
        assert_ne!(own.as_raw_fd(), slave);
        assert_ne!(
            flags_of(own.as_raw_fd()) & libc::O_NONBLOCK,
            0,
            "the copy's own description is blocking"
        );
        assert_eq!(
            flags_of(slave),
            before,
            "the given descriptor's flags changed"
        );

        // A pipe has no name: the bytes go through the given descriptor.
        let (mut read, write) = std::io::pipe().unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", "printf 'hello\\n'"]);
        let mut output = ClientOutput::on(&mut command);
        let mut client = Client(command.spawn().unwrap());
        client.0.wait().unwrap();
        output.put_through(write.as_raw_fd(), usize::MAX, Duration::from_secs(5));
        assert!(output.own.is_none(), "a pipe was opened by a name");
        let mut got = [0u8; 6];
        std::io::Read::read_exact(&mut read, &mut got).unwrap();
        assert_eq!(&got, b"hello\n");
    }
}

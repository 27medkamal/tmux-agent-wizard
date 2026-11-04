//! `taw watch …` and `taw seen` — the pipe-pane watcher's control surface. Ours alone
//! (herdr's server watches terminals itself; tmux has no daemon, so a watcher process
//! per pane does the job).

use clap::Subcommand;
use serde_json::{Value, json};

use super::common;
use super::envelope::CliError;
use super::{Ctx, Sub};
use crate::plugin::context;
use crate::tmux::ids;
use crate::watch::binary::{self, Binary};
use crate::watch::{self, Timing};

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Attach a watcher to one pane
    Attach {
        #[arg(value_name = "PANE")]
        pane: String,
    },
    /// Attach a watcher to every pane that has none
    AttachAll {
        /// Also start again every watcher that runs an older taw than the one installed (the
        /// ones `taw watch status` marks old), each from the taw it started from
        #[arg(long)]
        restart: bool,
    },
    /// Detach the watcher from one pane
    Detach {
        #[arg(value_name = "PANE")]
        pane: String,
    },
    /// The watcher body: reads the pane's piped output on stdin (run by `pipe-pane`)
    Run {
        #[arg(value_name = "PANE")]
        pane: String,
    },
    /// Which panes currently have a live watcher, and which of those run an older taw than
    /// the one installed
    Status,
}

pub(crate) fn run(ctx: &Ctx, cmd: Cmd) -> (Sub, anyhow::Result<Value>) {
    match cmd {
        Cmd::Attach { pane } => ("attach", attach(ctx, &pane)),
        Cmd::AttachAll { restart } => ("attach-all", attach_all(ctx, restart)),
        Cmd::Detach { pane } => ("detach", detach(ctx, &pane)),
        Cmd::Run { pane } => ("run", run_watcher(ctx, &pane)),
        Cmd::Status => ("status", status(ctx)),
    }
}

/// `attach` reports `attached: false` when `@agent-wizard-watch` is `off` — a user
/// opt-out, not a failure, so the tmux hooks that call this on every new pane stay quiet.
///
/// It holds the server's lock as `attach-all` does ([`watch::hold_sweeps`]): a pane made while
/// an `attach-all` runs is looked at by both, and the two would both open a pipe on it.
fn attach(ctx: &Ctx, pane: &str) -> anyhow::Result<Value> {
    let pane_id = common::resolve_pane(&ctx.tmux, pane)?;
    let _lock = watch::hold_sweeps(&ctx.tmux, &ctx.paths.state_dir);
    let attached = watch::attach(&ctx.tmux, &pane_id, &ctx.taw_bin)?;
    Ok(json!({
        "terminal_id": pane_id,
        "attached": attached,
    }))
}

/// `attached` is how many panes got a watcher they had none of. With `--restart`, `restarted`
/// is how many watchers that ran an older taw were started again, which `attached` does not
/// count, and `failed` is how many were let go of and could not be started, which leaves their
/// panes with none, with `note` saying so in words (`null` when none failed). A plain
/// `attach-all`, the plugin's own call at startup, reports what it always has.
///
/// Both hold the server's lock ([`watch::hold_sweeps`]) from the look at the panes to the last
/// pipe opened, so that two runs at once take turns.
fn attach_all(ctx: &Ctx, restart: bool) -> anyhow::Result<Value> {
    let _lock = watch::hold_sweeps(&ctx.tmux, &ctx.paths.state_dir);
    let attached = watch::attach_all(&ctx.tmux, &ctx.taw_bin)?;
    if !restart {
        return Ok(json!({ "attached": attached }));
    }
    let restart = watch::restart_old(&ctx.tmux, &ctx.taw_bin)?;
    Ok(json!({
        "attached": attached,
        "restarted": restart.restarted,
        "failed": restart.failed,
        "note": binary::failed_sentence(restart.failed),
    }))
}

fn detach(ctx: &Ctx, pane: &str) -> anyhow::Result<Value> {
    let pane_id = common::resolve_pane(&ctx.tmux, pane)?;
    watch::detach(&ctx.tmux, &pane_id)?;
    Ok(json!({ "terminal_id": pane_id }))
}

/// The watcher loop itself. Blocks until the pane closes or the pipe is removed, so its
/// envelope is printed only at the very end — tmux discards it either way.
///
/// Logging is set up by [`crate::cli::main`], which skips its own stderr logger for this
/// one verb and calls [`crate::watch::init_logging`] instead: `pipe-pane` inherits
/// whatever stderr tmux had, so a stderr log line here could land in a user's terminal.
fn run_watcher(ctx: &Ctx, pane: &str) -> anyhow::Result<Value> {
    let pane_id = common::resolve_pane(&ctx.tmux, pane)?;
    watch::run(
        &ctx.tmux,
        &ctx.cfg,
        &ctx.paths,
        &ctx.taw_bin,
        &pane_id,
        Timing::default(),
    )?;
    Ok(json!({ "terminal_id": pane_id }))
}

/// One row per pane on the server, not only the watched ones: `piped` and
/// `watcher_alive` can disagree, and seeing *which* is what makes a stuck pane
/// diagnosable (piped with a dead pid means a watcher died; a live pid with no pipe means
/// one was detached).
///
/// A live watcher's row also says whether its taw is the one installed: `binary` is `current`
/// or `old` (`null` when no watcher is alive), and an old one says why in `binary_note`. `old`
/// counts the ones a restart would start (`WatchStatus::restartable`), and `restart` says what
/// to run when there are any, or that watching is off when it is (`null` when there are none).
fn status(ctx: &Ctx) -> anyhow::Result<Value> {
    let statuses = watch::status(&ctx.tmux)?;
    let old = statuses.iter().filter(|w| w.restartable()).count();
    let panes: Vec<Value> = statuses
        .iter()
        .map(|w| {
            json!({
                "pane_id": ids::pane_id(&w.pane.session_id, &w.pane.pane_id),
                "terminal_id": w.pane.pane_id,
                "piped": w.piped,
                "watcher_alive": w.watcher_alive,
                "watch_pid": w.pane.agent.watch_pid,
                "binary": w.binary.as_ref().map(Binary::word),
                "binary_note": w.binary.as_ref().and_then(Binary::note),
                "agent": context::agent_json(&w.pane),
            })
        })
        .collect();
    // Whether watching is on matters only to what is said of an old watcher, so it is read then.
    let restart = if old == 0 {
        None
    } else {
        binary::restart_sentence(old, watch::watching_enabled(&ctx.tmux))
    };
    Ok(json!({
        "watched": panes.iter().filter(|p| p["piped"] == true).count(),
        "old": old,
        "restart": restart,
        "panes": panes,
    }))
}

/// `taw seen <pane>` — records that a pane has been looked at, which is what
/// distinguishes `done` (finished but unseen) from `idle`. Bound to
/// `after-select-pane`/`after-select-window`/`pane-focus-in` by the plugin script.
///
/// `--if-looked-at` is the form every seen hook of the plugin runs. A client that is attached to one session and
/// switched to another in one command line (`taw app` going in through the session you came from) passes
/// through the first, and tmux fires the hooks for it (`client-session-changed`, `client-focus-in`,
/// `pane-focus-in`): a pane nobody looks at is not marked. The job reads the pane when it runs, after the
/// switch, and a session a client is on is marked as before. Without the flag the pane is marked as asked.
///
/// `hook` is the hook that runs it ([`seen_hook`]): a focus hook ([`watch::FOCUS_HOOKS`]) leaves a pane
/// `taw unseen` marked as it is. Going into such a pane is selecting it, its window or its session.
pub(crate) fn seen(
    ctx: &Ctx,
    pane: &str,
    if_looked_at: bool,
    hook: Option<&str>,
) -> anyhow::Result<Value> {
    let pane_id = common::resolve_pane(&ctx.tmux, pane)
        .map_err(|_| CliError::not_found(format!("pane '{pane}' not found")))?;
    if if_looked_at && !looked_at(&ctx.tmux, &pane_id) {
        return Ok(json!({ "terminal_id": pane_id, "marked": false }));
    }
    if hook.is_some_and(|hook| watch::focus_keeps_unread(&ctx.tmux, &pane_id, hook)) {
        let reason = watch::KEPT_UNREAD;
        return Ok(json!({ "terminal_id": pane_id, "marked": false, "reason": reason }));
    }
    watch::mark_seen(&ctx.tmux, &ctx.cfg, &ctx.paths, &pane_id)?;
    Ok(json!({ "terminal_id": pane_id }))
}

/// The variable the plugin's seen hooks name themselves in, before the command in each hook's
/// `run-shell`: `TAW_SEEN_HOOK=pane-focus-in taw seen ...`. A variable, not an argument, so an older
/// taw (a plugin updated before its binary, or a binary download that failed) ignores it and still
/// marks the pane, where it would refuse an argument it does not know.
pub(crate) const SEEN_HOOK_VARIABLE: &str = "TAW_SEEN_HOOK";

/// The hook that runs `taw seen`, from [`SEEN_HOOK_VARIABLE`]; none when it is unset or empty.
pub(crate) fn seen_hook() -> Option<String> {
    std::env::var(SEEN_HOOK_VARIABLE)
        .ok()
        .filter(|hook| !hook.is_empty())
}

/// `taw unseen <pane>`: puts an agent idle after a finished turn that was looked at back to `done`,
/// with no notification, until someone goes into the pane ([`watch::mark_unseen`]). Marking nothing
/// is no failure: `marked` is false and `reason` says why.
pub(crate) fn unseen(ctx: &Ctx, pane: &str) -> anyhow::Result<Value> {
    let pane_id = common::resolve_pane(&ctx.tmux, pane)
        .map_err(|_| CliError::not_found(format!("pane '{pane}' not found")))?;
    Ok(
        match watch::mark_unseen(&ctx.tmux, &ctx.cfg, &ctx.paths, &pane_id)? {
            None => json!({ "terminal_id": pane_id, "marked": true }),
            Some(reason) => json!({ "terminal_id": pane_id, "marked": false, "reason": reason }),
        },
    )
}

/// Whether a client shows `pane` now: it is the active pane of the active window of the session some client is on.
/// The clients are asked, each for its own session, window and pane: a pane is also the pane of every session that
/// holds its window (sessions grouped with `new-session -t`, a window linked into two sessions), and asking the pane
/// answers for the one of them attached most lately, which can be one nobody is on. A pane that cannot be asked
/// about is not looked at.
fn looked_at(tmux: &crate::tmux::Tmux, pane: &str) -> bool {
    tmux.run(&["list-clients", "-F", "#{pane_id}"])
        .is_ok_and(|out| out.lines().any(|shown| shown.trim() == pane))
}

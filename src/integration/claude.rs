// Derived from herdr (https://github.com/herdrdev/herdr), Apache-2.0, modified for taw; see THIRD_PARTY_LICENSES.md.
//! Claude Code integration.
//!
//! Writes `<CLAUDE_CONFIG_DIR|~/.claude>/hooks/taw-agent-state.sh` and adds two entries to
//! `<same dir>/settings.json`: `hooks.StopFailure[*]`, matcher [`STOP_FAILURE_MATCHER`], which
//! records a turn that ended on an API error with `taw pane report-error`, and
//! `hooks.SessionStart[*]`, matcher
//! [`SESSION_START_MATCHER`] rather than `*` (v0.9.1, herdr `claude_settings.rs:19`): Grok
//! imports Claude's hooks wholesale but reports its own `new`/`load` sources rather than
//! Claude's five documented ones, so a wildcard matcher would make Grok invoke this
//! script too, relabelling the pane `claude` with Grok's session id. `upsert_hook_entry`
//! finds the previously-installed entry by the script path it names rather than by
//! matcher, so reinstalling over an older wildcard-matcher install migrates it to the
//! narrower one rather than adding a second entry, and a reinstall over an install made before
//! the StopFailure entry adds that entry once.
//!
//! Follows herdr's `claude` integration — see
//! `third_party/herdr/integrations/claude/herdr-agent-state.sh` and `settings.json`.

use super::{
    HOOKS_KEY, Incomplete, Report, Status, TemplateLang, env_dir, home_dir,
    json_hook_event_not_a_list, json_hook_events_in_shell, parse_version_marker,
    plan_json_hooks_in_shell, render_template, require_config_dir, sh_word,
    uninstall_json_hooks_in_shell, write_executable,
};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const TEMPLATE: &str = include_str!("templates/taw-agent-state-claude.sh");
const VERSION_MARKER_PREFIX: &str = "# TAW_INTEGRATION_VERSION=";
const EVENT: &str = "SessionStart";
const STOP_FAILURE_EVENT: &str = "StopFailure";
/// Every event an install registers, which uninstall takes out.
const EVENTS: [&str; 2] = [EVENT, STOP_FAILURE_EVENT];
const AGENT: &str = "claude";
// Follows herdr's src/integration/claude_settings.rs: the same matcher, and taw finds its
// own entry by the script path it names.
/// Claude's documented `SessionStart` sources. Follows herdr's `claude_settings.rs`
/// `SESSION_START_MATCHER`.
const SESSION_START_MATCHER: &str = "^(startup|resume|clear|compact|fork)$";
/// The `error` kinds of Claude's `StopFailure` hook that taw records: every kind Claude 2.1.316
/// names but `max_output_tokens`, which Claude itself does not count as a failure. The hook
/// script keeps the same list (`STOP_FAILURE_KINDS`), and drops any other kind.
const STOP_FAILURE_MATCHER: &str = "^(rate_limit|overloaded|authentication_failed|oauth_org_not_allowed|account_on_hold|verification_required|billing_error|invalid_request|model_not_found|server_error|cloud_credential_error|unknown)$";
/// What `taw integration status` says of an install whose settings have taw's SessionStart
/// entry and not its StopFailure one.
const STOP_FAILURE_MISSING: &str = "settings.json has taw's SessionStart hook and not its \
     StopFailure hook, so a Claude turn that ends on an API error does not show as error. Run \
     `taw integration install claude` again to add it.";
/// What `taw integration status` says when taw's SessionStart entry is there and `hooks.StopFailure`
/// is something other than a list (`{kind}`, "an object" say): an install refuses to edit it, so
/// the note names the key for the user to fix rather than saying to reinstall.
const STOP_FAILURE_NOT_A_LIST: &str = "settings.json has `hooks.StopFailure` as {kind}, not a list, \
     so taw cannot add its StopFailure hook and a Claude turn that ends on an API error does not \
     show as error. Make `hooks.StopFailure` a list, or take it out.";

fn config_dir() -> Result<PathBuf> {
    match env_dir("CLAUDE_CONFIG_DIR") {
        Some(dir) => Ok(dir),
        None => Ok(home_dir()?.join(".claude")),
    }
}

fn script_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("hooks").join("taw-agent-state.sh"))
}

fn settings_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("settings.json"))
}

fn sidecar_path(script: &Path) -> PathBuf {
    let mut name = script.as_os_str().to_owned();
    name.push(".orig.json");
    PathBuf::from(name)
}

/// The SessionStart entry an install writes. Claude runs a hook's command through a shell (its
/// hook runner starts `bash`, or PowerShell when the hook says so), so a script under the home
/// folder is named as `"$HOME/..."` and the settings carry no home folder; any other path is
/// absolute.
fn hook_entry(script: &Path) -> Value {
    json!({
        "matcher": SESSION_START_MATCHER,
        "hooks": [
            {
                "type": "command",
                "command": format!("bash {} session", sh_word(script)),
                "timeout": 10
            }
        ]
    })
}

/// The StopFailure entry an install writes: the same script, run with `failure`.
fn stop_failure_entry(script: &Path) -> Value {
    json!({
        "matcher": STOP_FAILURE_MATCHER,
        "hooks": [
            {
                "type": "command",
                "command": format!("bash {} failure", sh_word(script)),
                "timeout": 10
            }
        ]
    })
}

pub(super) fn install(taw_bin: &Path) -> Result<Report> {
    require_config_dir(&config_dir()?, AGENT)?;

    let script = script_path()?;
    let rendered = render_template(TEMPLATE, TemplateLang::Sh, taw_bin, AGENT);
    let settings = settings_path()?;
    let needle = script.to_string_lossy().into_owned();
    // Everything that can refuse the config is settled before a byte is written: no hook
    // script is published for a config this install then cannot edit.
    let settings_edit = plan_json_hooks_in_shell(
        &settings,
        &sidecar_path(&script),
        HOOKS_KEY,
        &needle,
        vec![
            (EVENT, hook_entry(&script)),
            (STOP_FAILURE_EVENT, stop_failure_entry(&script)),
        ],
        &sh_word(&script),
    )?;

    write_executable(&script, &rendered)?;
    settings_edit.apply()?;

    Ok(Report {
        agent: AGENT.to_string(),
        files: vec![script, settings],
        message: "installed claude integration".to_string(),
    })
}

pub(super) fn uninstall() -> Result<Report> {
    let script = script_path()?;
    let settings = settings_path()?;
    let needle = script.to_string_lossy().into_owned();

    uninstall_json_hooks_in_shell(
        &settings,
        &sidecar_path(&script),
        HOOKS_KEY,
        &needle,
        &EVENTS,
    )?;
    if script.exists() {
        std::fs::remove_file(&script).with_context(|| format!("removing {}", script.display()))?;
    }

    Ok(Report {
        agent: AGENT.to_string(),
        files: vec![script, settings],
        message: "uninstalled claude integration".to_string(),
    })
}

pub(super) fn status() -> Result<Status> {
    let script = script_path()?;
    let (installed, version) = match std::fs::read_to_string(&script) {
        Ok(contents) => (true, parse_version_marker(&contents, VERSION_MARKER_PREFIX)),
        Err(_) => (false, None),
    };
    let incomplete = if installed {
        settings_incomplete(&settings_path()?, &script)
    } else {
        None
    };
    Ok(Status {
        agent: AGENT.to_string(),
        installed,
        path: script,
        version,
        current: parse_version_marker(TEMPLATE, VERSION_MARKER_PREFIX),
        incomplete,
    })
}

/// What a reinstall would add to `settings`: the StopFailure entry, when taw's SessionStart
/// entry is there without it. A file with neither has nothing of taw's to complete. A
/// `hooks.StopFailure` that is not a list is the user's to fix (an install refuses it): named.
fn settings_incomplete(settings: &Path, script: &Path) -> Option<Incomplete> {
    let needle = script.to_string_lossy();
    let found = json_hook_events_in_shell(settings, HOOKS_KEY, &needle, &EVENTS);
    if !found.contains(&EVENT) {
        return None;
    }
    if let Some(kind) = json_hook_event_not_a_list(settings, HOOKS_KEY, STOP_FAILURE_EVENT) {
        return Some(Incomplete::Waiting(
            STOP_FAILURE_NOT_A_LIST.replace("{kind}", kind),
        ));
    }
    (!found.contains(&STOP_FAILURE_EVENT))
        .then(|| Incomplete::Reinstall(STOP_FAILURE_MISSING.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hook script drops what the matcher would not let through: both name the same kinds.
    #[test]
    fn the_hook_script_keeps_the_kinds_of_the_stop_failure_matcher() {
        let matched: Vec<&str> = STOP_FAILURE_MATCHER
            .trim_start_matches("^(")
            .trim_end_matches(")$")
            .split('|')
            .collect();
        assert_eq!(matched.len(), 12);
        assert!(!matched.contains(&"max_output_tokens"));
        let line = TEMPLATE
            .lines()
            .find(|line| line.starts_with("STOP_FAILURE_KINDS = "))
            .expect("the template's STOP_FAILURE_KINDS line");
        let listed: Vec<&str> = line.split('"').skip(1).step_by(2).collect();
        assert_eq!(listed, matched);
    }
}

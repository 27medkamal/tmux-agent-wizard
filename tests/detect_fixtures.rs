//! Claude screens, matched against the bundled rules.
//!
//! These pin the one thing that must not drift: that the vendored manifests still
//! produce herdr's verdicts on real terminal output.
//!
//! `claude-permission.txt` is hand-edited, not captured: the dialog Claude Code draws
//! is boxed, and `claude-permission-boxed.txt` keeps that captured form. The box makes
//! every `visible_blocker` rule in `claude.toml` unreachable, so the unboxed copy
//! exists to exercise the evidence flags at all. Both are asserted below; the boxed
//! one pins the gap.

use taw::detect::{AgentState, ManifestSource, Snapshot, evaluate, identify, parse_manifest};

fn claude() -> taw::detect::LoadedManifest {
    parse_manifest(
        include_str!("../src/detect/manifests/claude.toml"),
        ManifestSource::Bundled,
    )
    .unwrap()
}

/// The bundled Claude manifest plus taw's own supplement rules, exactly as
/// `ManifestStore::load` produces with `[detection] supplements = true` (the
/// default).
fn claude_with_supplement() -> taw::detect::LoadedManifest {
    let mut manifest = claude();
    manifest
        .append_supplement(include_str!("../src/detect/supplements/claude.toml"))
        .unwrap();
    manifest
}

fn screen(name: &str) -> String {
    std::fs::read_to_string(format!("tests/fixtures/screens/{name}")).unwrap()
}

/// `osc_title` for every fixture test below that is not itself testing an OSC rule:
/// the idle-looking static prefix, so the OSC title contributes only an idle signal
/// at priority 250, which any real screen rule (every claude.toml rule at or above
/// priority 900) still outranks — the same convention
/// `claude_2_1_241_dot_spinner_is_idle_with_upstream_rules_and_working_with_override`
/// above already uses.
const FAKE_IDLE_OSC_TITLE: &str = "✳ fake task";

fn evaluate_screen(
    manifest: &taw::detect::LoadedManifest,
    fixture: &str,
) -> taw::detect::Evaluation {
    let s = screen(fixture);
    evaluate(
        manifest,
        &Snapshot {
            content: &s,
            osc_title: FAKE_IDLE_OSC_TITLE,
            osc_progress: "",
        },
    )
}

#[test]
fn claude_idle_prompt_box_is_idle() {
    let s = screen("claude-idle.txt");
    let e = evaluate(
        &claude(),
        &Snapshot {
            content: &s,
            osc_title: "✳ fake task",
            osc_progress: "",
        },
    );
    assert_eq!(e.state, AgentState::Idle);
    assert_eq!(e.matched_rule.unwrap().id, "live_prompt_box");
}

#[test]
fn claude_2_1_227_spinner_is_working() {
    let s = screen("claude-2.1.227-working.txt");
    let e = evaluate(
        &claude(),
        &Snapshot {
            content: &s,
            osc_title: "✻ fake task",
            osc_progress: "",
        },
    );
    assert_eq!(e.state, AgentState::Working);
    assert_eq!(e.matched_rule.unwrap().id, "live_turn_working");
}

#[test]
fn claude_permission_prompt_is_blocked() {
    let s = screen("claude-permission.txt");
    let e = evaluate(
        &claude(),
        &Snapshot {
            content: &s,
            osc_title: "✳ fake task",
            osc_progress: "",
        },
    );
    assert_eq!(e.state, AgentState::Blocked);
    assert!(e.visible_blocker, "matched {:?}", e.matched_rule);
}

/// Pins a gap in herdr's current Claude rules, so an upstream fix flips this test
/// instead of landing unnoticed.
///
/// Claude Code draws the permission dialog inside a `╭ │ ╰` box, and `│` is not
/// whitespace, so every `visible_blocker` rule — all of which gate on `^`-anchored
/// option lines such as `(?i)^\s*❯?\s*1\.\s*yes\b` — fails against a captured
/// screen. Only `legacy_no_prompt_blocker` (priority 300) is left, and it raises no
/// evidence flag: the state is right but nothing downstream can tell this apart from
/// prompt-like text in the scrollback. When herdr teaches those rules to skip a box
/// border, this test starts failing and the fix should be vendored rather than
/// worked around here.
#[test]
fn claude_boxed_permission_prompt_reaches_no_visible_blocker_rule() {
    let s = screen("claude-permission-boxed.txt");
    let e = evaluate(
        &claude(),
        &Snapshot {
            content: &s,
            osc_title: "✳ fake task",
            osc_progress: "",
        },
    );
    assert_eq!(e.state, AgentState::Blocked);
    assert!(!e.visible_blocker);
    assert_eq!(
        e.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("legacy_no_prompt_blocker")
    );
}

/// Claude's folder trust question, which it asks at startup in a folder it has not been told to
/// trust. `claude-2.1.286-trust-folder.txt` is laid out from the strings Claude Code 2.1.286 draws
/// its `TrustDialog` with (read from its binary): the "Accessing workspace:" panel, the safety
/// question, "No, exit" focused first, "Yes, I trust this folder", and the enter and escape chords
/// at its foot. A question waiting on the user is `blocked`, which is why its answer, `idle`, was
/// once taken for a finished turn (`watch::state`, step 11 of `decide`).
#[test]
fn claude_2_1_286_folder_trust_question_is_blocked() {
    for manifest in [claude(), claude_with_supplement()] {
        let e = evaluate_screen(&manifest, "claude-2.1.286-trust-folder.txt");
        assert_eq!(e.state, AgentState::Blocked);
        assert!(e.visible_blocker);
        assert_eq!(
            e.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some("live_blocked_form")
        );
    }
}

/// The manifests taw compiles in are herdr's, byte for byte, and `third_party/herdr/manifests/`
/// keeps the same bytes for comparison. A refresh that reaches only one of the two, or a hand
/// edit to a bundled copy, fails here: taw's own rules belong in `src/detect/supplements/`.
#[test]
fn every_bundled_manifest_is_byte_identical_to_its_vendored_copy() {
    for id in taw::detect::bundled_ids() {
        let bundled = std::fs::read(format!("src/detect/manifests/{id}.toml")).unwrap();
        let vendored = std::fs::read(format!("third_party/herdr/manifests/{id}.toml"))
            .unwrap_or_else(|e| panic!("{id}: no vendored copy: {e}"));
        assert!(
            bundled == vendored,
            "{id}.toml differs between src/detect/manifests/ and third_party/herdr/manifests/"
        );
    }

    // Antigravity is bundled under the id `agy`; herdr's file name for it is kept beside it, and
    // that second copy has to carry the same bytes.
    let agy = std::fs::read("src/detect/manifests/agy.toml").unwrap();
    let antigravity = std::fs::read("third_party/herdr/manifests/antigravity.toml")
        .unwrap_or_else(|e| panic!("antigravity: no vendored copy: {e}"));
    assert!(
        agy == antigravity,
        "agy.toml differs from third_party/herdr/manifests/antigravity.toml"
    );
}

#[test]
fn every_bundled_manifest_parses() {
    for id in taw::detect::bundled_ids() {
        let text = std::fs::read_to_string(format!("src/detect/manifests/{id}.toml")).unwrap();
        parse_manifest(&text, ManifestSource::Bundled).unwrap_or_else(|e| panic!("{id}: {e}"));
    }
}

#[test]
fn identity_uses_command_or_hint_never_screen() {
    assert_eq!(identify("claude", None).as_deref(), Some("claude"));
    assert_eq!(identify("claude-code", None).as_deref(), Some("claude")); // alias in claude.toml
    assert_eq!(identify("docker", None), None);
    assert_eq!(
        identify("docker", Some("claude")).as_deref(),
        Some("claude")
    );
    assert_eq!(identify("zsh", None), None);
}

// ---------------------------------------------------------------------------
// Claude Code 2.1.258 — taw's own detection supplements. Captures for four gaps in herdr's published rules: the `●`
// spinner glyph, vim mode's `-- INSERT --` footer prefix, a background shell still
// running after a turn ends, and a Stop-hooks phase after Claude's own reply. A fifth,
// the `✳` frame of a wait for background agents, is drawn from the vim capture.
// ---------------------------------------------------------------------------

#[test]
fn claude_2_1_258_dot_spinner_is_working_with_supplement_idle_without() {
    let with_supplement =
        evaluate_screen(&claude_with_supplement(), "claude-2.1.258-working-dot.txt");
    assert_eq!(with_supplement.state, AgentState::Working);
    assert_eq!(
        with_supplement.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("taw_live_turn_working_dot")
    );

    let without_supplement = evaluate_screen(&claude(), "claude-2.1.258-working-dot.txt");
    assert_eq!(without_supplement.state, AgentState::Idle);
    assert_eq!(
        without_supplement
            .matched_rule
            .as_ref()
            .map(|r| r.id.as_str()),
        Some("live_prompt_box"),
        "upstream behaviour is idle — if this fails, herdr fixed it upstream"
    );
}

#[test]
fn claude_2_1_258_vim_footer_working_turn_is_working_via_the_bundled_rule() {
    // The vim-mode `-- INSERT --` footer here only decorates the *auto-mode*
    // status line, not the live-turn spinner line, so this fixture's working
    // verdict comes from the existing bundled `live_turn_working` (its glyph class
    // already includes ✽ U+273D) — the supplement changes nothing for this screen.
    // It still pins the gap `taw_live_turn_working_vim_footer` exists for: a vim
    // footer prefix on the *spinner* line itself must not stop that line matching.
    let e = evaluate_screen(&claude_with_supplement(), "claude-2.1.258-working-vim.txt");
    assert_eq!(e.state, AgentState::Working);
    assert_eq!(
        e.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("live_turn_working")
    );
}

/// herdr 2026.09.11.1 (v0.9.1) added `✳` (U+2733) to `live_turn_working`'s spinner
/// class: Claude Code 2.1.258 draws that frame too, and the manifest before it read every
/// `✳` frame of a turn as the prompt box's idle — `done` in the background. The screen is
/// the vim capture with its `✽` frame swapped for `✳`, under a working title that no
/// title rule matches, so only the spinner line can say working.
#[test]
fn claude_2_1_258_asterisk_frame_is_working_with_the_bundled_manifest() {
    let s = screen("claude-2.1.258-working-vim.txt").replacen(
        "\u{273D} Combobulating\u{2026}",
        "\u{2733} Combobulating\u{2026}",
        1,
    );
    assert!(
        s.contains("\u{2733} Combobulating"),
        "the fixture's spinner line moved; this test no longer swaps its frame"
    );
    let e = evaluate(
        &claude(),
        &Snapshot {
            content: &s,
            osc_title: "\u{273B} fake task",
            osc_progress: "",
        },
    );
    assert_eq!(e.state, AgentState::Working);
    assert_eq!(
        e.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("live_turn_working")
    );
    assert!(e.visible_working);
}

/// The same `✳` frame, while Claude waits for its background agents. herdr's
/// `background_agents_working` reads that wait as working, but 2026.09.11.1 added `✳` only
/// to `live_turn_working`, and the wait line has no `…` for that rule to see: the prompt box
/// below it reads idle, which is `done` in the background while Claude is still waiting.
/// `taw_background_agents_working_asterisk` is the missing frame. The screen is the vim
/// capture with its spinner line replaced by the wait, under a title no title rule matches,
/// so only the wait line can say working.
#[test]
fn claude_background_agents_wait_in_the_asterisk_frame_is_working_with_supplement() {
    let frame = |glyph: char, wait: &str| {
        let s = screen("claude-2.1.258-working-vim.txt").replacen(
            "\u{273D} Combobulating\u{2026}",
            &format!("{glyph} {wait}"),
            1,
        );
        assert!(
            s.contains(wait),
            "the fixture's spinner line moved; this test no longer draws the wait"
        );
        s
    };
    let read = |manifest: &taw::detect::LoadedManifest, content: &str| {
        evaluate(
            manifest,
            &Snapshot {
                content,
                osc_title: "\u{273B} fake task",
                osc_progress: "",
            },
        )
    };
    let rule = |e: &taw::detect::Evaluation| e.matched_rule.as_ref().map(|r| r.id.clone());
    let two = "Waiting for 2 background agents to finish";

    // A frame herdr's class knows: the bundled rule reads the wait as working, so the
    // screen is the shape that rule expects.
    let known = read(&claude(), &frame('\u{2736}', two));
    assert_eq!(known.state, AgentState::Working);
    assert_eq!(rule(&known).as_deref(), Some("background_agents_working"));

    for wait in [two, "Waiting for 1 background agent to finish"] {
        let asterisk = frame('\u{2733}', wait);
        let upstream = read(&claude(), &asterisk);
        assert_eq!(upstream.state, AgentState::Idle, "{wait}");
        assert_eq!(
            rule(&upstream).as_deref(),
            Some("live_prompt_box"),
            "upstream behaviour is idle — if this fails, herdr fixed it upstream"
        );
        let supplemented = read(&claude_with_supplement(), &asterisk);
        assert_eq!(supplemented.state, AgentState::Working, "{wait}");
        assert_eq!(
            rule(&supplemented).as_deref(),
            Some("taw_background_agents_working_asterisk")
        );
        assert!(supplemented.visible_working);
    }
}

#[test]
fn claude_2_1_258_background_shell_is_working_with_supplement_idle_without() {
    let with_supplement = evaluate_screen(
        &claude_with_supplement(),
        "claude-2.1.258-shell-running.txt",
    );
    assert_eq!(with_supplement.state, AgentState::Working);
    assert_eq!(
        with_supplement.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("taw_background_shell_working")
    );

    let without_supplement = evaluate_screen(&claude(), "claude-2.1.258-shell-running.txt");
    assert_eq!(without_supplement.state, AgentState::Idle);
    assert_eq!(
        without_supplement
            .matched_rule
            .as_ref()
            .map(|r| r.id.as_str()),
        Some("live_prompt_box"),
        "upstream behaviour is idle — if this fails, herdr fixed it upstream"
    );
}

#[test]
fn claude_2_1_258_background_shell_dialog_still_reads_blocked() {
    // Regression: a permission dialog over a still-running background shell must
    // keep reading blocked — `live_blocked_form` (priority 980) has to outrank the
    // new `taw_background_shell_working` (965), not the other way around.
    let e = evaluate_screen(
        &claude_with_supplement(),
        "claude-2.1.258-shell-running-dialog.txt",
    );
    assert_eq!(e.state, AgentState::Blocked);
    assert_eq!(
        e.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("live_blocked_form")
    );
}

#[test]
fn claude_2_1_258_continuing_after_a_background_command_is_working() {
    let e = evaluate_screen(&claude_with_supplement(), "claude-2.1.258-continuing.txt");
    assert_eq!(e.state, AgentState::Working);
}

/// A turn running its Stop hooks after Claude's own reply is still working, not
/// idle — an idle verdict there is exactly the false notification this project
/// exists to avoid, so `taw_stop_hooks_working` reads it directly by the literal
/// phrase rather than the spinner shape.
///
/// `live_turn_working` (bundled) cannot see this line on its own: the status line is
/// `✶ Mustering… (running stop hooks… 1/2 · 6s · ↓ 4 tokens)`, which has *two*
/// ellipses. Its bullet-glyph clause is `.*…(?:\s+\(\d+[smh](?:\s|·)|\s*$)` — greedy
/// `.*…` binds to the last ellipsis first, landing right before `1/2 · 6s …`, which
/// is not `\(\d+[smh]`, so that alternative fails; backtracking to the first
/// ellipsis then requires `\(\d+[smh]` right after `(`, but finds `(running`
/// instead. `taw_stop_hooks_working` sidesteps the timer shape entirely by matching
/// the literal phrase "running stop hooks".
#[test]
fn claude_2_1_258_stop_hooks_running_after_finish_is_working() {
    let e = evaluate_screen(&claude_with_supplement(), "claude-2.1.258-stop-hooks.txt");
    assert_eq!(e.state, AgentState::Working);
    assert_eq!(
        e.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("taw_stop_hooks_working")
    );
}

// ---------------------------------------------------------------------------
// Claude Code with sub-agents running: taw's own `taw_subagent_running`. While a Claude has sub-agents it lists them under the prompt
// box, one row each, and a main agent that has ended its turn is at its prompt with the
// list still counting. herdr reads that as idle, and the watcher writes `done` with the
// work unfinished. The layout is what a Claude draws, from a capture of one; the names and
// the words in the rows are made up.
// ---------------------------------------------------------------------------

#[test]
fn claude_prompt_box_with_a_running_sub_agent_is_working_with_supplement_idle_without() {
    let with_supplement =
        evaluate_screen(&claude_with_supplement(), "claude-subagents-running.txt");
    assert_eq!(with_supplement.state, AgentState::Working);
    assert_eq!(
        with_supplement.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("taw_subagent_running")
    );
    assert!(with_supplement.visible_working);

    let without_supplement = evaluate_screen(&claude(), "claude-subagents-running.txt");
    assert_eq!(without_supplement.state, AgentState::Idle);
    assert_eq!(
        without_supplement
            .matched_rule
            .as_ref()
            .map(|r| r.id.as_str()),
        Some("live_prompt_box"),
        "upstream behaviour is idle, if this fails herdr fixed it upstream"
    );
}

#[test]
fn claude_prompt_box_with_a_sub_agent_that_has_only_started_is_working_with_supplement() {
    // An agent that has not counted a token yet shows its time alone, `3s`, at the end of
    // its row, in the list under `main`. The same layout as the running capture, with
    // the status of the last row shortened to its time.
    let with_supplement =
        evaluate_screen(&claude_with_supplement(), "claude-subagents-starting.txt");
    assert_eq!(with_supplement.state, AgentState::Working);
    assert_eq!(
        with_supplement.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("taw_subagent_running")
    );
    assert!(with_supplement.visible_working);

    let without_supplement = evaluate_screen(&claude(), "claude-subagents-starting.txt");
    assert_eq!(without_supplement.state, AgentState::Idle);
    assert_eq!(
        without_supplement
            .matched_rule
            .as_ref()
            .map(|r| r.id.as_str()),
        Some("live_prompt_box"),
        "upstream behaviour is idle, if this fails herdr fixed it upstream"
    );
}

#[test]
fn claude_prompt_box_with_every_sub_agent_idle_is_idle_with_supplement() {
    let e = evaluate_screen(&claude_with_supplement(), "claude-subagents-idle.txt");
    assert_eq!(e.state, AgentState::Idle);
    assert_eq!(
        e.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("live_prompt_box")
    );
    assert!(e.visible_idle);
}

/// The same screens with a background shell counted in the footer before the agents key
/// (`· 1 shell · ← for agents`, as Claude draws it while one runs) read working whatever the
/// sub-agents do: Claude takes the turn up again when the shell ends. The key after the count hid
/// it from the footer rule, which read a count only at the end of the footer.
#[test]
fn claude_sub_agent_screens_with_a_running_shell_in_the_footer_are_working() {
    for fixture in [
        "claude-subagents-idle.txt",
        "claude-subagents-running.txt",
        "claude-subagents-starting.txt",
    ] {
        let s = screen(fixture);
        let footer = "⏵⏵ auto mode on · ← for agents";
        assert!(s.contains(footer), "{fixture}");
        let content = s.replace(footer, "⏵⏵ auto mode on · 1 shell · ← for agents");
        let e = evaluate(
            &claude_with_supplement(),
            &Snapshot {
                content: &content,
                osc_title: FAKE_IDLE_OSC_TITLE,
                osc_progress: "",
            },
        );
        assert_eq!(e.state, AgentState::Working, "{fixture}");
        assert_eq!(
            claude_rule_id(&e),
            Some("taw_background_shell_working"),
            "{fixture}"
        );
    }
}

#[test]
fn claude_dialog_under_a_running_sub_agent_list_still_reads_blocked() {
    // A dialog that does not take the prompt away is drawn under the box and its list, as
    // the background shell's dialog above is. The list is above its rule, and the blocker
    // is what reads.
    let mut dialog = screen("claude-subagents-running.txt");
    dialog.push_str(&"─".repeat(100));
    dialog.push_str(
        "\n Which parser should the builder use?\n\n ❯ 1. The old one\n   2. The new one\n\n Enter to confirm · Esc to cancel\n",
    );
    let e = evaluate(
        &claude_with_supplement(),
        &Snapshot {
            content: &dialog,
            osc_title: FAKE_IDLE_OSC_TITLE,
            osc_progress: "",
        },
    );
    assert_eq!(e.state, AgentState::Blocked);
    assert_eq!(
        e.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("live_blocked_form")
    );
    assert!(e.visible_blocker);
}

// ---------------------------------------------------------------------------
// Claude Code 2.1.316 draws its spinner line with a tip row under it while a turn runs
// (`  ⎿  Tip: ...`), and no `esc to interrupt` in its footer. The spinner line is the only
// sign of the turn, and the turn rules look for it in the bottom 12 non-empty lines.
// Rows under the prompt box (sub-agent and teammate rows, a draft of several lines in
// the box) push it out of those 12, and the screen read as the prompt box at rest: a
// `done`, with the tip as its body, while the turn was still running.
// ---------------------------------------------------------------------------

fn claude_rule_id(e: &taw::detect::Evaluation) -> Option<&str> {
    e.matched_rule.as_ref().map(|r| r.id.as_str())
}

#[test]
fn claude_2_1_316_turn_with_a_tip_and_little_under_the_box_is_working() {
    let e = evaluate_screen(&claude_with_supplement(), "claude-2.1.316-working-tip.txt");
    assert_eq!(e.state, AgentState::Working);
    assert_eq!(claude_rule_id(&e), Some("live_turn_working"));
}

#[test]
fn claude_2_1_316_turn_with_many_rows_under_the_box_is_working() {
    let e = evaluate_screen(
        &claude_with_supplement(),
        "claude-2.1.316-working-tip-subagents.txt",
    );
    assert_eq!(e.state, AgentState::Working, "{:?}", claude_rule_id(&e));
    assert_eq!(
        claude_rule_id(&e),
        Some("taw_turn_spinner_above_prompt_box")
    );
    assert!(e.visible_working);

    let without_supplement = evaluate_screen(&claude(), "claude-2.1.316-working-tip-subagents.txt");
    assert_eq!(
        claude_rule_id(&without_supplement),
        Some("live_prompt_box"),
        "upstream behaviour is idle, if this fails herdr fixed it upstream"
    );
}

#[test]
fn claude_2_1_316_turn_with_a_long_draft_in_the_box_is_working() {
    let e = evaluate_screen(
        &claude_with_supplement(),
        "claude-2.1.316-working-tip-long-input.txt",
    );
    assert_eq!(e.state, AgentState::Working, "{:?}", claude_rule_id(&e));
    assert_eq!(
        claude_rule_id(&e),
        Some("taw_turn_spinner_above_prompt_box")
    );
}

/// A finished answer whose own lines look like a spinner line (a quoted one, or a list item
/// ending in an ellipsis) is idle: Claude indents every reply line after the first, and the
/// rule reads a spinner only in the first column, where Claude draws it.
#[test]
fn claude_2_1_316_finished_answer_with_a_spinner_shaped_line_in_it_is_idle() {
    for fixture in [
        "claude-2.1.316-finished-quoting-a-spinner-subagents.txt",
        "claude-2.1.316-finished-list-ending-in-an-ellipsis-subagents.txt",
    ] {
        let e = evaluate_screen(&claude_with_supplement(), fixture);
        assert_eq!(
            e.state,
            AgentState::Idle,
            "{fixture}: {:?}",
            claude_rule_id(&e)
        );
        assert_eq!(claude_rule_id(&e), Some("live_prompt_box"), "{fixture}");
    }
}

/// A turn running its Stop hooks, a hook whose status message holds a bracket and a `·`, a
/// narrow pane's `(thinking)` spinner and a turn under an earlier reply that asked "Would you
/// like to ..." all stay working when rows under the box push the spinner line out of the
/// bottom lines.
#[test]
fn claude_2_1_316_other_turn_shapes_with_many_rows_under_the_box_are_working() {
    for fixture in [
        "claude-2.1.316-stop-hooks-subagents.txt",
        "claude-2.1.316-working-hook-status-with-a-bracket-subagents.txt",
        "claude-2.1.316-working-narrow-thinking-subagents.txt",
        "claude-2.1.316-working-after-a-question-subagents.txt",
    ] {
        let e = evaluate_screen(&claude_with_supplement(), fixture);
        assert_eq!(
            e.state,
            AgentState::Working,
            "{fixture}: {:?}",
            claude_rule_id(&e)
        );
        assert_eq!(
            claude_rule_id(&e),
            Some("taw_turn_spinner_above_prompt_box"),
            "{fixture}"
        );
    }
}

/// In a pane of about 35 to 47 columns Claude 2.1.316 draws its thinking or tool text in
/// the spinner's bracket in place of the time. Such a turn stays working when sub-agent rows
/// under the box push the spinner line out of the bottom lines.
#[test]
fn claude_2_1_316_mid_width_thinking_text_with_many_rows_under_the_box_is_working() {
    let fixture = "claude-2.1.316-working-thinking-some-more-narrow-subagents.txt";
    let e = evaluate_screen(&claude_with_supplement(), fixture);
    assert_eq!(e.state, AgentState::Working, "{:?}", claude_rule_id(&e));
    assert_eq!(
        claude_rule_id(&e),
        Some("taw_turn_spinner_above_prompt_box")
    );
    let without_supplement = evaluate_screen(&claude(), fixture);
    assert_eq!(
        claude_rule_id(&without_supplement),
        Some("live_prompt_box"),
        "upstream behaviour is idle, if this fails herdr fixed it upstream"
    );
}

/// Every text Claude 2.1.316 puts first in the spinner's bracket (its spinner component:
/// the time, the tokens, a hook's status, the thinking and tool text) reads working in place
/// of the mid-width fixture's spinner line; a bracket that starts with none of them, as a
/// reply line may, does not.
#[test]
fn claude_2_1_316_every_spinner_bracket_shape_with_many_rows_under_the_box_is_working() {
    let fixture = "claude-2.1.316-working-thinking-some-more-narrow-subagents.txt";
    let base = screen(fixture);
    let spinner = "\u{2736} Proofreading\u{2026} (thinking some more)";
    assert!(base.contains(spinner), "{fixture} has no spinner line");
    let evaluate_line = |line: &str| {
        let content = base.replace(spinner, line);
        evaluate(
            &claude_with_supplement(),
            &Snapshot {
                content: &content,
                osc_title: FAKE_IDLE_OSC_TITLE,
                osc_progress: "",
            },
        )
    };
    for bracket in [
        "(still thinking)",
        "(thinking more)",
        "(deep in thought)",
        "(still thinking with high effort)",
        "(thought for 4s)",
        "(running tool for 12s)",
        "(ran tool for 3s)",
        "(picking the thought back up)",
        "(picking the thought back up (2 of 3))",
        "(12s)",
        "(\u{2193} 3.4k tokens)",
        "(running PostToolUse hooks\u{2026} 1/2)",
        "(Checking the format\u{2026} \u{b7} 4s)",
        // A hook's status message is drawn verbatim, so it may hold a bracket or a `·`.
        "(Formatting (prettier)\u{2026} \u{b7} 12s \u{b7} \u{2193} 3.4k tokens)",
        "(Formatting (prettier)\u{2026})",
        "(Lint \u{b7} fmt\u{2026} \u{b7} 4s)",
    ] {
        let line = format!("\u{2736} Proofreading\u{2026} {bracket}");
        let e = evaluate_line(&line);
        assert_eq!(
            claude_rule_id(&e),
            Some("taw_turn_spinner_above_prompt_box"),
            "{line}"
        );
        assert_eq!(e.state, AgentState::Working, "{line}");
    }
    // Claude draws its spinner as a still `●` with reduced motion.
    for line in [
        "\u{25cf} Proofreading\u{2026} (12s \u{b7} \u{2193} 3.4k tokens)",
        "\u{25cf} Proofreading\u{2026} (thinking some more)",
    ] {
        let e = evaluate_line(line);
        assert_eq!(e.state, AgentState::Working, "{line}");
    }
    // A reply under the `●` bullet Claude draws off macOS: no bracket, or one that is not the
    // spinner's whole tail.
    for reply in [
        "\u{25cf} Hmm\u{2026} (see above)",
        "\u{25cf} Let me check\u{2026}",
        "\u{25cf} Let me think\u{2026} (thinking it over, the parser is fine).",
        "\u{25cf} Checked the lexer\u{2026} (and the parser\u{2026} both fine).",
        "\u{25cf} Ran the suite\u{2026} (running it twice):",
        "\u{25cf} Let me think\u{2026} (thinking it over)",
    ] {
        let e = evaluate_line(reply);
        assert_eq!(
            e.state,
            AgentState::Idle,
            "{reply}: {:?}",
            claude_rule_id(&e)
        );
        assert_eq!(claude_rule_id(&e), Some("live_prompt_box"), "{reply}");
    }
}

/// A finished turn off macOS, where Claude's reply bullet is `●`, whose last reply starts
/// with a verb, an ellipsis and a bracket (`● Ran the suite… (running it twice):`), with no
/// `✻ Worked for` line and many rows under the box: the reply is no spinner, so the screen
/// reads idle and the turn gets its done.
#[test]
fn claude_2_1_316_finished_dot_reply_with_an_ellipsis_and_a_bracket_is_idle() {
    let e = evaluate_screen(
        &claude_with_supplement(),
        "claude-2.1.316-finished-dot-reply-with-an-ellipsis-and-a-bracket-subagents.txt",
    );
    assert_eq!(e.state, AgentState::Idle, "{:?}", claude_rule_id(&e));
    assert_eq!(claude_rule_id(&e), Some("live_prompt_box"));
}

/// A dialog drawn in place of the prompt box, holding two rules of its own, under a spinner
/// in the first column: the spinner rule proves a real box follows the spinner (its `❯`
/// line and its bottom border with no rule under it), so the dialog keeps its own rule and
/// the screen never reads working through the spinner.
#[test]
fn claude_2_1_316_dialog_with_two_rules_under_a_spinner_is_not_working() {
    let fixture = "claude-2.1.316-dialog-with-two-rules-under-a-spinner.txt";
    let e = evaluate_screen(&claude_with_supplement(), fixture);
    assert_ne!(e.state, AgentState::Working, "{:?}", claude_rule_id(&e));
    assert_ne!(
        claude_rule_id(&e),
        Some("taw_turn_spinner_above_prompt_box")
    );
}

/// A dialog drawn under the prompt box with a rule of its own (the layout of the 2.1.258
/// capture's dialog), under a running turn's spinner: the box is followed by another rule,
/// so the spinner rule does not read the screen, whatever the dialog's own rules make of it.
#[test]
fn claude_2_1_316_dialog_under_the_box_is_not_read_through_the_spinner() {
    let base = screen("claude-2.1.316-working-tip-subagents.txt");
    let footer = "  -- INSERT -- \u{23f5}\u{23f5} auto mode on \u{b7} \u{2190} for agents\n";
    let (above, _) = base.split_once(footer).expect("the fixture's footer");
    let rule = "\u{2500}".repeat(100);
    let content = format!(
        "{above}{footer}\n{rule}\n Ready to code?\n\n Here is Claude's plan:\n\n  1. Split the error path out of the parser.\n\n Claude has written up a plan and is ready to execute. Would you like to proceed?\n\n \u{276f} 1. Yes, and auto-accept edits\n   2. Yes, and manually approve edits\n   3. No, keep planning\n"
    );
    let e = evaluate(
        &claude_with_supplement(),
        &Snapshot {
            content: &content,
            osc_title: FAKE_IDLE_OSC_TITLE,
            osc_progress: "",
        },
    );
    let spinner_rule = e
        .evaluated_rules
        .iter()
        .find(|rule| rule.id == "taw_turn_spinner_above_prompt_box")
        .expect("the supplement's spinner rule");
    assert!(!spinner_rule.matched, "{:?}", claude_rule_id(&e));
    assert_ne!(e.state, AgentState::Working, "{:?}", claude_rule_id(&e));
}

#[test]
fn claude_2_1_316_finished_turn_with_many_rows_under_the_box_is_idle() {
    let e = evaluate_screen(
        &claude_with_supplement(),
        "claude-2.1.316-finished-subagents.txt",
    );
    assert_eq!(e.state, AgentState::Idle);
    assert_eq!(claude_rule_id(&e), Some("live_prompt_box"));
    assert!(e.visible_idle);
}

// ---------------------------------------------------------------------------
// Claude Code 2.1.340: a turn that ends with background work still running.

/// A turn that ends with shells and a monitor still running is working: Claude takes it up again
/// when one of them reports, by itself. 2.1.340 lists every kind of task it has in one list
/// (`2 shells, 1 monitor`), and its footer ends in the agents key; neither was read, and the pane
/// went `done` in the middle of the work.
#[test]
fn claude_2_1_340_turn_with_shells_and_a_monitor_running_is_working() {
    let e = evaluate_screen(
        &claude_with_supplement(),
        "claude-2.1.340-background-shells-and-monitor.txt",
    );
    assert_eq!(e.state, AgentState::Working, "{:?}", claude_rule_id(&e));
    assert_eq!(claude_rule_id(&e), Some("taw_background_shell_working"));
    assert!(e.visible_working);
    // herdr's rules alone read the prompt box at rest.
    let upstream = evaluate_screen(
        &claude(),
        "claude-2.1.340-background-shells-and-monitor.txt",
    );
    assert_eq!(upstream.state, AgentState::Idle);
}

/// Once the summary has scrolled away, the footer alone says a shell is still running.
#[test]
fn claude_2_1_340_footer_counting_a_shell_before_the_agents_key_is_working() {
    let e = evaluate_screen(
        &claude_with_supplement(),
        "claude-2.1.340-background-shell-footer.txt",
    );
    assert_eq!(e.state, AgentState::Working, "{:?}", claude_rule_id(&e));
    assert_eq!(claude_rule_id(&e), Some("taw_background_shell_working"));
}

/// The agents key (`← 2 agents`) is drawn with no sub-agent running, so a finished turn whose
/// footer has it and no count of tasks is done, read from its prompt box.
#[test]
fn claude_2_1_340_finished_turn_with_the_agents_key_alone_is_idle() {
    let e = evaluate_screen(
        &claude_with_supplement(),
        "claude-2.1.340-finished-agents-key.txt",
    );
    assert_eq!(e.state, AgentState::Idle, "{:?}", claude_rule_id(&e));
    assert_eq!(claude_rule_id(&e), Some("live_prompt_box"));
}

/// A turn waiting to send its request to the API again is working, in each form Claude draws the
/// wait in, for as long as it lasts: it read as the prompt box alone, `done`, in the middle of the
/// turn. The same words anywhere but the spinner's line, and a finished turn's summary, are no wait.
#[test]
fn claude_2_1_340_turn_waiting_to_retry_the_api_is_working() {
    let e = evaluate_screen(&claude_with_supplement(), "claude-2.1.340-api-retry.txt");
    assert_eq!(e.state, AgentState::Working, "{:?}", claude_rule_id(&e));
    assert_eq!(claude_rule_id(&e), Some("taw_api_retry_working"));

    let screen = screen("claude-2.1.340-api-retry.txt");
    let line = "✻ Waiting for API response · will retry in 2m 40s · check your network";
    assert!(screen.contains(line));
    for (shape, working) in [
        (
            "✻ Waiting for API response · will retry in 9s · check your network",
            true,
        ),
        ("✢ Waiting for API response · next try in 1m 5s", true),
        (
            "· Waiting for API response · retrying, waiting up to 30s",
            true,
        ),
        (
            "✳ Waiting for API response · retrying once, waiting up to 2m",
            true,
        ),
        ("✽ Waiting for API response · attempt 3", true),
        ("✶ Waiting for API response", true),
        // Reduced motion's still frame, with the retry's own words after it.
        ("● Waiting for API response · will retry in 9s", true),
        ("● Waiting for API response · attempt 3", true),
        ("● Waiting for API response · retrying", true),
        (
            "⏺ Claude said: Waiting for API response · will retry in 9s",
            false,
        ),
        ("  Waiting for API response · will retry in 9s", false),
        ("✻ Worked for 38s · done 2:41 pm", false),
        // `●` is the reply bullet off macOS: a reply that starts with the words is no wait.
        ("● Waiting for API response is what the spinner says", false),
        ("● Waiting for API response", false),
        // In the `●` frame, `· retrying` counts only as a whole word.
        ("● Waiting for API response · retryingfoo", false),
        // A reply's indented line is never the spinner, whatever its first character.
        ("  ✻ Waiting for API response · attempt 3", false),
    ] {
        let e = evaluate(
            &claude_with_supplement(),
            &Snapshot {
                content: &screen.replace(line, shape),
                osc_title: FAKE_IDLE_OSC_TITLE,
                osc_progress: "",
            },
        );
        assert_eq!(
            e.state == AgentState::Working,
            working,
            "{shape:?}: {:?} {:?}",
            e.state,
            claude_rule_id(&e)
        );
    }
}

/// The spinner lines read off panes whose `taw agent wait --state done` had returned in the middle
/// of the turn (Claude Code 2.1.332): each, above the 2.1.340 prompt box and its footer with the
/// agents key, is a turn still running, in both footers a turn can have.
#[test]
fn claude_2_1_332_spinner_lines_from_the_early_done_reports_are_working() {
    let rule = "─".repeat(120);
    for spinner in [
        "· Nesting… (2m 57s)",
        "✳ Nesting… (10m 18s)",
        "✻ Nesting… (running PostToolUse hooks…)",
        "✽ Whatchamacalliting… (5m 18s)",
        "✢ Polishing… (3m 2s · ↓ 18.2k tokens · thought for 1s)",
    ] {
        for footer in [
            "-- INSERT -- ⏵⏵ auto mode on · ← 2 agents",
            "-- INSERT -- ⏵⏵ auto mode on · 1 shell · ← 2 agents",
        ] {
            let content = format!(
                "⏺ Bash(cargo test --lib policy)\n  ⎿  Running…\n\n{spinner}\n\n{rule}\n❯ \n{rule}\n  ctx 179K · Opus 5.5 · effort max\n  {footer}\n"
            );
            let e = evaluate(
                &claude_with_supplement(),
                &Snapshot {
                    content: &content,
                    osc_title: FAKE_IDLE_OSC_TITLE,
                    osc_progress: "",
                },
            );
            assert_eq!(
                e.state,
                AgentState::Working,
                "{spinner} / {footer}: {:?}",
                claude_rule_id(&e)
            );
        }
    }
}

/// Every shape of the list of background tasks Claude draws, on the summary line and in the footer,
/// and what is no such list.
#[test]
fn claude_background_task_lists_read_working_in_each_shape() {
    let rule = "─".repeat(60);
    let screen = |summary: &str, footer: &str| {
        format!("⏺ Started.\n\n{summary}\n\n{rule}\n❯ \n{rule}\n  {footer}\n")
    };
    let read = |summary: &str, footer: &str| {
        let content = screen(summary, footer);
        let e = evaluate(
            &claude_with_supplement(),
            &Snapshot {
                content: &content,
                osc_title: FAKE_IDLE_OSC_TITLE,
                osc_progress: "",
            },
        );
        (e.state, claude_rule_id(&e).map(str::to_string))
    };
    let working = (
        AgentState::Working,
        Some("taw_background_shell_working".to_string()),
    );
    for summary in [
        "✻ Cogitated for 18s · done 5:55 pm · 1 shell still running",
        "✻ Churned for 9s · done 2:24 pm · 2 shells, 1 monitor still running",
        "✻ Worked for 1m 2s · 1 monitor still running",
        "✻ Baked for 3s · 1 shell, 2 monitors, 1 workflow still running",
        "✻ Baked for 3s · 1 shell and 1 agent still running",
    ] {
        assert_eq!(
            read(summary, "-- INSERT -- ⏵⏵ auto mode on · ← 2 agents"),
            working,
            "{summary}"
        );
    }
    for footer in [
        "-- INSERT -- ⏵⏵ auto mode on · 1 shell",
        "⏵⏵ auto mode on · 2 shells, 1 monitor · ← 2 agents",
        "⏵⏵ accept edits on · 1 monitor · ← for agents",
        "-- NORMAL -- ⏵⏵ auto mode on · 3 tasks",
        // Plan mode, and default mode, which shows no permission mode: the same pieces with the
        // mode part changed or gone.
        "⏸ plan mode on (shift+tab to cycle) · 1 shell",
        "-- INSERT -- ⏸ plan mode on · 1 shell · ← 2 agents",
        "? for shortcuts · 2 shells, 1 monitor",
        "-- INSERT -- 1 shell · ← 2 agents",
        "-- NORMAL -- 2 tasks",
        "1 shell · ← 2 agents",
    ] {
        assert_eq!(read("✻ Worked for 38s", footer), working, "{footer}");
    }
    // Reduced motion's still frame on the summary, in the summary's own shape.
    assert_eq!(
        read(
            "● Churned for 9s · done 2:24 pm · 2 shells, 1 monitor still running",
            "-- INSERT -- ⏵⏵ auto mode on · ← 2 agents"
        ),
        working
    );
    // No count of tasks: the agents key, the mode's hint, or a reply that says "still running".
    let idle = (AgentState::Idle, Some("live_prompt_box".to_string()));
    for footer in [
        "-- INSERT -- ⏵⏵ auto mode on · ← 2 agents",
        "⏵⏵ auto mode on (shift+tab to cycle) · ← for agents",
        "⏵⏵ auto mode on · ← 1 shell",
        "⏸ plan mode on · ← 2 agents",
        // A status line's own count, after its other parts, is not Claude's.
        "ctx 237K · Opus 5.5 · 3 tasks",
        // A count with nothing else on its line is not read: a reply's line can be the same.
        "2 tasks",
    ] {
        assert_eq!(read("✻ Worked for 38s", footer), idle, "{footer}");
    }
    assert_eq!(
        read(
            "⏺ The server is still running · 2 people still running it",
            "⏵⏵ auto mode on"
        ),
        idle
    );
    // A reply that quotes a summary (a pasted bug report) is no work: the summary is drawn in the
    // first column after a spinner frame, and a reply's lines start with its bullet or two blanks.
    for reply in [
        "⏺ The footer said: ✻ Churned for 9s · 2 shells still running",
        "  ✻ Churned for 9s · done 2:24 pm · 2 shells still running",
        "  the pane read done · 2 shells still running",
        "● The pane read done · 2 shells still running",
    ] {
        assert_eq!(
            read(reply, "-- INSERT -- ⏵⏵ auto mode on · ← 2 agents"),
            idle,
            "{reply}"
        );
    }
}

// ---------------------------------------------------------------------------
// Antigravity CLI 1.5.27 (`agy`): its manifest and taw's supplement.

fn agy() -> taw::detect::LoadedManifest {
    parse_manifest(
        include_str!("../src/detect/manifests/agy.toml"),
        ManifestSource::Bundled,
    )
    .unwrap()
}

fn agy_with_supplement() -> taw::detect::LoadedManifest {
    let mut manifest = agy();
    manifest
        .append_supplement(include_str!("../src/detect/supplements/agy.toml"))
        .unwrap();
    manifest
}

fn agy_read(manifest: &taw::detect::LoadedManifest, fixture: &str) -> (AgentState, Option<String>) {
    let s = screen(fixture);
    let e = evaluate(
        manifest,
        &Snapshot {
            content: &s,
            osc_title: "",
            osc_progress: "",
        },
    );
    (e.state, e.matched_rule.map(|rule| rule.id))
}

/// agy's workspace trust question is a dialog at every width: blocked, so `agent start` comes back
/// with it and `agent prompt` refuses to type into it.
#[test]
fn agy_trust_question_is_blocked_at_every_width() {
    for fixture in [
        "agy-1.5.27-trust.txt",
        "agy-1.5.27-trust-60-columns.txt",
        "agy-1.5.27-trust-40-columns.txt",
    ] {
        assert_eq!(
            agy_read(&agy_with_supplement(), fixture),
            (AgentState::Blocked, Some("taw_trust_prompt".to_string())),
            "{fixture}"
        );
    }
}

/// agy at its prompt is idle by a rule of its own, a draft in the box too and in either vim mode,
/// so that `agent start` can tell it from a start that has not drawn; a turn is still working.
#[test]
fn agy_prompt_box_is_idle_and_its_turn_working() {
    for fixture in [
        "agy-1.5.27-idle.txt",
        "agy-1.5.27-idle-draft-vim-insert.txt",
        "agy-1.5.27-idle-draft-vim-normal.txt",
    ] {
        assert_eq!(
            agy_read(&agy_with_supplement(), fixture),
            (AgentState::Idle, Some("taw_prompt_box_idle".to_string())),
            "{fixture}"
        );
        // herdr's rules know no idle: the frame was the fallback's, as a half-drawn start is.
        assert_eq!(agy_read(&agy(), fixture).1, None, "{fixture}");
    }
    let (state, rule) = agy_read(&agy_with_supplement(), "agy-1.5.27-working.txt");
    assert_eq!(state, AgentState::Working, "{rule:?}");
    assert_ne!(rule.as_deref(), Some("taw_prompt_box_idle"));
}

/// A reply that quotes the trust question's choices inside its own text, with agy's prompt box
/// under it, is no dialog.
#[test]
fn agy_reply_quoting_the_trust_choices_is_not_blocked() {
    let rule = "─".repeat(60);
    let content = format!(
        "> what does the trust dialog say?\n  It asks: Yes, I trust this folder / No, exit\n\n{rule}\n> \n{rule}\n? for shortcuts                 auto · Gemini 4 Neon · xhigh\n"
    );
    let e = evaluate(
        &agy_with_supplement(),
        &Snapshot {
            content: &content,
            osc_title: "",
            osc_progress: "",
        },
    );
    assert_eq!(e.state, AgentState::Idle);
    assert_eq!(
        e.matched_rule.map(|rule| rule.id).as_deref(),
        Some("taw_prompt_box_idle")
    );
}

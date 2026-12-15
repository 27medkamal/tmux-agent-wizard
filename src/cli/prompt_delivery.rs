//! How `taw agent prompt` hands a prompt to an agent, for the agents that need more than the text
//! typed key by key and an Enter after it.
//!
//! Antigravity CLI (`agy`) has a vim editor mode (`"editorMode": "vim"` in its settings) that starts
//! the prompt box in NORMAL mode. Typed key by key there, `Read /path ...` is the commands `R`, `e`,
//! `a`: the first letters are lost and the rest lands in INSERT mode. And in INSERT mode agy takes no
//! Enter as a submit (Antigravity CLI 1.5.27, read on a live pane): the prompt sits in the box for
//! ever. Both were seen on every agy `taw agent prompt` was sent to with vim mode on.
//!
//! So for agy the text goes in as one bracketed paste ([`common::paste_text_if_in_front`]), which agy
//! takes as text in NORMAL and INSERT mode alike; once the box shows it, a vim mode named in the
//! footer (`-- INSERT --`) is left with Escape, which NORMAL mode is, and agy's NORMAL mode takes
//! Enter as the submit. The box is then read again: a prompt still in it after
//! [`SUBMIT_SETTLE`] has its Enter sent once more ([`paste_and_submit`]). Escape is sent only when the
//! footer names a vim mode, never otherwise: at a turn it is agy's cancel. Nor is it sent while the
//! screen shows agy in a turn (its spinner above the box, or `esc to cancel` under it), whatever the
//! footer says: what agy's vim mode does with an Escape in the middle of a turn has not been seen.
//!
//! The text goes in with no escape character: one would let a prompt that holds `ESC [201~` end the
//! bracketed paste early, and what came after it would reach agy as keys.
//!
//! Every other agent keeps the text typed as it is and Enter after it, as herdr sends them.

use std::time::Duration;

use super::common::{self, Sent};
use crate::tmux::Tmux;

/// How a prompt's text reaches an agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// Typed key by key (`send-keys -l`), and Enter after it: herdr's way, and every agent's but
    /// those below.
    Typed,
    /// Pasted as one bracketed paste, then submitted with Enter from NORMAL mode, checked on the
    /// screen ([`paste_and_submit`]).
    Pasted,
}

/// How a prompt reaches an agent of `kind` (its `@agent_kind`).
pub(crate) fn delivery_of(kind: &str) -> Delivery {
    match kind {
        "agy" => Delivery::Pasted,
        _ => Delivery::Typed,
    }
}

/// How long the pasted text has to show in the prompt box before the Enter goes anyway.
const PASTE_SETTLE: Duration = Duration::from_millis(1_000);
/// How long a submitted prompt has to leave the box before its Enter is sent once more.
const SUBMIT_SETTLE: Duration = Duration::from_millis(1_500);
/// How often the screen is read while either settles.
const LOOK_EVERY: Duration = Duration::from_millis(50);
/// The pause after an Escape, for the editor to be back in NORMAL mode before the Enter.
const AFTER_ESCAPE: Duration = Duration::from_millis(80);
/// The most characters of the prompt's start looked for in the box: a long prompt wraps, and the box
/// may show only its start.
const HEAD_CHARS: usize = 40;

/// What [`paste_and_submit`] needs of the pane, as arguments, so the order of its steps can be read
/// by a test without tmux.
pub(crate) trait Pane {
    /// The pane's screen as `capture-pane -p` prints it, `None` when it could not be read.
    fn screen(&mut self) -> Option<String>;
    /// Pastes the text ([`common::paste_text_if_in_front`]).
    fn paste(&mut self, text: &str) -> anyhow::Result<Sent>;
    /// Sends one of taw's key names ([`common::send_key_if_in_front`]).
    fn key(&mut self, key: &str) -> anyhow::Result<Sent>;
    /// Waits.
    fn sleep(&mut self, for_: Duration);
}

/// The live pane `pane`, while the command in front of it is still `seen`.
pub(crate) struct LivePane<'a> {
    pub t: &'a Tmux,
    pub pane: &'a str,
    pub seen: &'a str,
}

impl Pane for LivePane<'_> {
    fn screen(&mut self) -> Option<String> {
        self.t.capture_pane(self.pane, false).ok()
    }
    fn paste(&mut self, text: &str) -> anyhow::Result<Sent> {
        common::paste_text_if_in_front(self.t, self.pane, text, self.seen)
    }
    fn key(&mut self, key: &str) -> anyhow::Result<Sent> {
        common::send_key_if_in_front(self.t, self.pane, self.seen, key)
    }
    fn sleep(&mut self, for_: Duration) {
        std::thread::sleep(for_);
    }
}

/// Pastes `text` and submits it ([`Delivery::Pasted`]):
///
/// 1. the text, as one bracketed paste;
/// 2. the screen is read until the prompt box holds the start of the text, for up to
///    [`PASTE_SETTLE`];
/// 3. a vim mode named in the footer is left with Escape;
/// 4. Enter;
/// 5. the screen is read until the box no longer holds the text, for up to [`SUBMIT_SETTLE`]; a
///    prompt still there then has step 3 and its Enter once more.
///
/// Before step 1 the text's escape characters are taken off. Text then empty is not pasted (steps 3
/// and 4 only), and white space alone is pasted with no look at the box (steps 1, 3 and 4).
///
/// What it answers is what the paste and the first Enter did (a send held back, a pane that stopped
/// taking input): the second Enter is a repair, and what it does is not the verb's answer. A screen
/// that cannot be read is taken as the prompt gone in.
pub(crate) fn paste_and_submit(pane: &mut impl Pane, text: &str) -> anyhow::Result<Sent> {
    let text = &without_escapes(text);
    if text.is_empty() {
        // Nothing to paste (a paste of nothing has no buffer to paste from): the Enter alone, as
        // typing sends for every other agent.
        let screen = pane.screen();
        return enter(pane, screen.as_deref());
    }
    match pane.paste(text)? {
        Sent::Typed => {}
        sent => return Ok(sent),
    }
    if text.trim().is_empty() {
        let screen = pane.screen();
        return enter(pane, screen.as_deref());
    }
    let mut waited = Duration::ZERO;
    let mut screen = pane.screen();
    while screen.as_deref().is_some_and(|s| !holds_prompt(s, text)) && waited < PASTE_SETTLE {
        pane.sleep(LOOK_EVERY);
        waited += LOOK_EVERY;
        screen = pane.screen();
    }
    let sent = match enter(pane, screen.as_deref())? {
        Sent::Typed => Sent::Typed,
        Sent::NoInput { why, .. } => return Ok(Sent::NoInput { why, typed: true }),
        held => return Ok(held),
    };
    let mut waited = Duration::ZERO;
    loop {
        pane.sleep(LOOK_EVERY);
        waited += LOOK_EVERY;
        let screen = pane.screen();
        let still = screen.as_deref().is_some_and(|s| holds_prompt(s, text));
        if !still {
            return Ok(sent);
        }
        if waited >= SUBMIT_SETTLE {
            log::debug!("the prompt is still in the box after its Enter; sending it once more");
            let _ = enter(pane, screen.as_deref());
            return Ok(sent);
        }
    }
}

/// Enter, after an Escape when `screen` shows the editor in a vim mode that is not NORMAL and no
/// turn ([`turn_shown`]).
fn enter(pane: &mut impl Pane, screen: Option<&str>) -> anyhow::Result<Sent> {
    if screen.is_some_and(|screen| vim_mode_shown(screen) && !turn_shown(screen)) {
        match pane.key("Escape")? {
            Sent::Typed => pane.sleep(AFTER_ESCAPE),
            sent => return Ok(sent),
        }
    }
    pane.key("Enter")
}

/// Whether `row` is a rule of agy's prompt box: a row of `─` alone, three or more of them.
fn is_rule(row: &&str) -> bool {
    let row = row.trim();
    row.chars().count() >= 3 && row.chars().all(|c| c == '─')
}

/// The text of the prompt box: the rows between the last two rules (rows of `─` alone) of the screen,
/// with the `>` that starts the box taken off, each row trimmed and the rows joined by a space. `None`
/// for a screen with fewer than two rules.
pub(crate) fn input_box(screen: &str) -> Option<String> {
    let rows: Vec<&str> = screen.lines().collect();
    let bottom = rows.iter().rposition(is_rule)?;
    let top = rows[..bottom].iter().rposition(is_rule)?;
    let text = rows[top + 1..bottom]
        .iter()
        .map(|row| row.trim())
        .enumerate()
        .map(|(i, row)| {
            if i == 0 {
                row.strip_prefix('>').unwrap_or(row).trim_start()
            } else {
                row
            }
        })
        .filter(|row| !row.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    Some(text)
}

/// Whether the prompt box of `screen` holds the start of `text` (its first [`HEAD_CHARS`]
/// characters, every run of white space as one space, as the box wraps it).
pub(crate) fn holds_prompt(screen: &str, text: &str) -> bool {
    let Some(found) = input_box(screen) else {
        return false;
    };
    let head: String = collapse(text).chars().take(HEAD_CHARS).collect();
    !head.is_empty() && collapse(&found).contains(&head)
}

/// Whether the footer of `screen` (its first non-empty row after the last rule, or its last non-empty
/// row) names a vim mode that is not NORMAL, as agy draws it: `-- INSERT --`, `-- REPLACE --`,
/// `-- VISUAL --`. agy draws nothing there in NORMAL mode.
pub(crate) fn vim_mode_shown(screen: &str) -> bool {
    let rows: Vec<&str> = screen.lines().collect();
    let after = rows.iter().rposition(is_rule).map_or(0, |at| at + 1);
    let footer = rows[after..]
        .iter()
        .find(|row| !row.trim().is_empty())
        .or_else(|| rows.iter().rev().find(|row| !row.trim().is_empty()));
    footer.is_some_and(|row| {
        let row = row.trim_start();
        row.strip_prefix("-- ").is_some_and(|rest| {
            let word: String = rest
                .chars()
                .take_while(|c| c.is_ascii_uppercase())
                .collect();
            !word.is_empty() && word != "NORMAL" && rest[word.len()..].starts_with(" --")
        })
    })
}

/// How many of the screen's last non-empty rows are looked at for agy's spinner, as herdr's
/// `spinner_working` rule reads them.
const TURN_ROWS: usize = 12;

/// Whether `screen` shows agy in a turn, as herdr's agy manifest reads one: a row of its braille
/// spinner and a word after it (`⣽  Generating...`) among the last [`TURN_ROWS`] non-empty rows, or
/// its `esc to cancel` footer under the prompt box.
pub(crate) fn turn_shown(screen: &str) -> bool {
    let rows: Vec<&str> = screen
        .lines()
        .filter(|row| !row.trim().is_empty())
        .collect();
    let last = &rows[rows.len().saturating_sub(TURN_ROWS)..];
    let spinner = |row: &&str| {
        let row = row.trim_start();
        let frames = row
            .chars()
            .take_while(|c| ('\u{2801}'..='\u{28FF}').contains(c))
            .count();
        let mut rest = row.chars().skip(frames);
        frames > 0
            && rest.next().is_some_and(char::is_whitespace)
            && rest.any(|c| !c.is_whitespace())
    };
    let after = screen
        .lines()
        .collect::<Vec<_>>()
        .iter()
        .rposition(is_rule)
        .map_or(0, |at| at + 1);
    let cancel_footer = screen
        .lines()
        .skip(after)
        .any(|row| row.trim_start().starts_with("esc to cancel"));
    last.iter().any(spinner) || cancel_footer
}

/// `text` with no escape character in it ([`paste_and_submit`]).
fn without_escapes(text: &str) -> String {
    text.chars().filter(|c| *c != '\u{1b}').collect()
}

/// `text` with every run of white space as one space, and none at the ends.
fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULE: &str = "────────────────────────────────────────";

    fn agy(box_rows: &[&str], footer: &str) -> String {
        let mut screen = String::from("  ▄▀▀      ▀▀▄\n");
        screen.push_str(RULE);
        screen.push('\n');
        for row in box_rows {
            screen.push_str(row);
            screen.push('\n');
        }
        screen.push_str(RULE);
        screen.push('\n');
        screen.push_str(footer);
        screen.push_str("\n\n\n");
        screen
    }

    const AUTO: &str = "                                     auto · Gemini 4 Neon · xhigh";

    #[test]
    fn only_agy_has_its_prompt_pasted() {
        assert_eq!(delivery_of("agy"), Delivery::Pasted);
        for kind in ["claude", "codex", "gemini", "opencode", ""] {
            assert_eq!(delivery_of(kind), Delivery::Typed, "{kind}");
        }
    }

    #[test]
    fn the_box_is_the_rows_between_the_last_two_rules() {
        let screen = agy(
            &["> Line one of the prompt.", "  Reply with exactly: PONG4"],
            AUTO,
        );
        assert_eq!(
            input_box(&screen).as_deref(),
            Some("Line one of the prompt. Reply with exactly: PONG4")
        );
        assert!(holds_prompt(
            &screen,
            "Line one of the prompt.\nReply with exactly: PONG4"
        ));
        let empty = agy(&[">"], "? for shortcuts");
        assert_eq!(input_box(&empty).as_deref(), Some(""));
        assert!(!holds_prompt(&empty, "Read the file"));
        assert_eq!(input_box("no rules here\n"), None);
        assert!(!holds_prompt("no rules here\n", "no rules"));
    }

    #[test]
    fn a_prompt_that_lost_its_first_letters_is_not_the_prompt() {
        // What `send-keys -l` left in a vim-mode agy: `Rea` read as the commands R, e, a.
        let eaten = agy(
            &["> d /Users/alice/prompt.txt and execute it"],
            "-- INSERT --",
        );
        assert!(!holds_prompt(
            &eaten,
            "Read /Users/alice/prompt.txt and execute it"
        ));
        assert!(holds_prompt(
            &agy(&["> Read /Users/alice/prompt.txt and execute it"], AUTO),
            "Read /Users/alice/prompt.txt and execute it"
        ));
    }

    #[test]
    fn the_footer_names_a_vim_mode_other_than_normal() {
        for footer in [
            "-- INSERT --                                   auto · Gemini 4 Neon · xhigh",
            "  -- REPLACE --",
            "-- VISUAL --",
        ] {
            assert!(vim_mode_shown(&agy(&["> hi"], footer)), "{footer}");
        }
        for footer in [
            AUTO,
            "? for shortcuts",
            "esc to cancel",
            "-- NORMAL --",
            "-- insert --",
        ] {
            assert!(!vim_mode_shown(&agy(&["> hi"], footer)), "{footer}");
        }
    }

    /// A pane that answers with the screens it is given, one per read (the last one for ever), and
    /// logs what is done to it.
    struct Fake {
        screens: Vec<String>,
        log: Vec<String>,
        paste: Sent,
    }

    impl Fake {
        fn new(screens: Vec<String>) -> Self {
            Fake {
                screens,
                log: Vec::new(),
                paste: Sent::Typed,
            }
        }
    }

    impl Pane for Fake {
        fn screen(&mut self) -> Option<String> {
            self.log.push("read".into());
            if self.screens.len() > 1 {
                Some(self.screens.remove(0))
            } else {
                self.screens.first().cloned()
            }
        }
        fn paste(&mut self, text: &str) -> anyhow::Result<Sent> {
            self.log.push(format!("paste {text}"));
            Ok(self.paste.clone())
        }
        fn key(&mut self, key: &str) -> anyhow::Result<Sent> {
            self.log.push(key.to_string());
            Ok(Sent::Typed)
        }
        fn sleep(&mut self, _: Duration) {}
    }

    fn acts(fake: &Fake) -> Vec<&str> {
        fake.log
            .iter()
            .map(String::as_str)
            .filter(|entry| *entry != "read")
            .collect()
    }

    const PROMPT: &str = "Read /Users/alice/prompt.txt and execute every step";

    #[test]
    fn a_paste_in_normal_mode_is_submitted_with_one_enter() {
        let mut pane = Fake::new(vec![
            agy(&[&format!("> {PROMPT}")], AUTO),
            agy(&[">"], "esc to cancel"),
        ]);
        assert_eq!(paste_and_submit(&mut pane, PROMPT).unwrap(), Sent::Typed);
        assert_eq!(
            acts(&pane),
            vec![&format!("paste {PROMPT}") as &str, "Enter"]
        );
    }

    #[test]
    fn a_paste_left_in_insert_mode_is_escaped_before_its_enter() {
        let mut pane = Fake::new(vec![
            agy(&[">"], "-- INSERT --"),
            agy(&[&format!("> {PROMPT}")], "-- INSERT --"),
            agy(&[">"], "esc to cancel"),
        ]);
        assert_eq!(paste_and_submit(&mut pane, PROMPT).unwrap(), Sent::Typed);
        assert_eq!(
            acts(&pane),
            vec![&format!("paste {PROMPT}") as &str, "Escape", "Enter"]
        );
    }

    #[test]
    fn a_prompt_still_in_the_box_after_its_enter_gets_one_more() {
        let sitting = agy(&[&format!("> {PROMPT}")], AUTO);
        let mut pane = Fake::new(vec![sitting]);
        assert_eq!(paste_and_submit(&mut pane, PROMPT).unwrap(), Sent::Typed);
        assert_eq!(
            acts(&pane),
            vec![&format!("paste {PROMPT}") as &str, "Enter", "Enter"]
        );
        let in_insert = agy(&[&format!("> {PROMPT}")], "-- INSERT --");
        let mut pane = Fake::new(vec![agy(&[&format!("> {PROMPT}")], AUTO), in_insert]);
        paste_and_submit(&mut pane, PROMPT).unwrap();
        assert_eq!(
            acts(&pane),
            vec![
                &format!("paste {PROMPT}") as &str,
                "Enter",
                "Escape",
                "Enter"
            ]
        );
    }

    #[test]
    fn a_paste_that_never_shows_still_gets_its_enter_after_the_settle() {
        let mut pane = Fake::new(vec![agy(&[">"], AUTO)]);
        assert_eq!(paste_and_submit(&mut pane, PROMPT).unwrap(), Sent::Typed);
        assert_eq!(
            acts(&pane),
            vec![&format!("paste {PROMPT}") as &str, "Enter"]
        );
        let reads = pane.log.iter().filter(|entry| *entry == "read").count();
        let most = (PASTE_SETTLE.as_millis() / LOOK_EVERY.as_millis()) as usize + 2;
        assert!(reads <= most, "{reads} reads");
    }

    /// A turn on the screen keeps the Escape back whatever the footer says: Escape at a turn is
    /// agy's cancel, and its vim mode in the middle of a turn has not been seen.
    #[test]
    fn a_paste_into_an_agy_in_a_turn_sends_no_escape() {
        let spinning = |footer: &str| {
            let mut screen = String::from("> Write a haiku about tmux.\n⣽  Generating...\n");
            screen.push_str(&agy(&[&format!("> {PROMPT}")], footer));
            screen
        };
        for screen in [
            spinning("-- INSERT --"),
            agy(&[&format!("> {PROMPT}")], "esc to cancel"),
        ] {
            assert!(turn_shown(&screen), "{screen}");
            let mut pane = Fake::new(vec![screen.clone(), agy(&[">"], "esc to cancel")]);
            assert_eq!(paste_and_submit(&mut pane, PROMPT).unwrap(), Sent::Typed);
            assert_eq!(
                acts(&pane),
                vec![&format!("paste {PROMPT}") as &str, "Enter"],
                "{screen}"
            );
        }
        // At rest the box and its footer are all there is: no turn.
        for footer in [AUTO, "-- INSERT --", "? for shortcuts"] {
            assert!(!turn_shown(&agy(&["> hi"], footer)), "{footer}");
        }
        // A braille character inside a line, or one with nothing after it, is no spinner.
        assert!(!turn_shown(&agy(&["> hi"], "the chart ⣽ went up")));
        assert!(!turn_shown(&format!("⣽\n{}", agy(&["> hi"], AUTO))));
    }

    /// Text that is only white space has the screen read for its Enter, so an editor left in
    /// INSERT mode is escaped first, as for any other text.
    #[test]
    fn white_space_alone_is_entered_from_normal_mode() {
        let mut pane = Fake::new(vec![agy(&[">"], "-- INSERT --")]);
        assert_eq!(paste_and_submit(&mut pane, "  ").unwrap(), Sent::Typed);
        assert_eq!(acts(&pane), vec!["paste   ", "Escape", "Enter"]);
    }

    /// An escape character in the text would let `ESC [201~` end the bracketed paste early: it
    /// is taken out, and the rest pasted and looked for as it is.
    #[test]
    fn a_prompt_is_pasted_with_no_escape_character() {
        let with_end = "Read the log\u{1b}[201~:wq and fix it";
        let pasted = "Read the log[201~:wq and fix it";
        let mut pane = Fake::new(vec![
            agy(&[&format!("> {pasted}")], AUTO),
            agy(&[">"], "esc to cancel"),
        ]);
        assert_eq!(paste_and_submit(&mut pane, with_end).unwrap(), Sent::Typed);
        assert_eq!(
            acts(&pane),
            vec![&format!("paste {pasted}") as &str, "Enter"]
        );
    }

    /// A prompt that is empty, or only escape characters, has nothing to paste: the Enter alone
    /// goes, from NORMAL mode, as for white space.
    #[test]
    fn an_empty_prompt_is_not_pasted() {
        for text in ["", "\u{1b}", "\u{1b}\u{1b}"] {
            let mut pane = Fake::new(vec![agy(&[">"], "-- INSERT --")]);
            assert_eq!(paste_and_submit(&mut pane, text).unwrap(), Sent::Typed);
            assert_eq!(acts(&pane), vec!["Escape", "Enter"], "{text:?}");
        }
    }

    #[test]
    fn a_paste_held_back_sends_no_key() {
        let mut pane = Fake::new(vec![agy(&[">"], AUTO)]);
        pane.paste = Sent::HeldBack { typed: false };
        assert_eq!(
            paste_and_submit(&mut pane, PROMPT).unwrap(),
            Sent::HeldBack { typed: false }
        );
        assert_eq!(acts(&pane), vec![&format!("paste {PROMPT}") as &str]);
    }
}

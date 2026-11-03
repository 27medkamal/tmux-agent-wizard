//! docs/cli.md names every group of `taw --help`, and only those, so the list cannot drift.

mod common;

use std::collections::BTreeSet;

fn groups_of_help() -> BTreeSet<String> {
    let out = std::process::Command::new(common::taw_bin())
        .arg("--help")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .output()
        .expect("taw --help runs");
    let help = String::from_utf8_lossy(&out.stdout).into_owned();
    help.lines()
        .skip_while(|line| !line.starts_with("Commands:"))
        .skip(1)
        .take_while(|line| line.starts_with("  "))
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| *name != "help")
        .map(str::to_string)
        .collect()
}

fn groups_of_doc() -> BTreeSet<String> {
    let doc = std::fs::read_to_string(common::repo_root().join("docs/cli.md")).unwrap();
    let from = doc
        .find("Groups: ")
        .expect("docs/cli.md has no Groups line");
    let list = &doc[from..];
    let list = &list[..list.find("\n\n").unwrap_or(list.len())];
    list.split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

#[test]
fn cli_md_lists_exactly_the_groups_of_taw_help() {
    let help = groups_of_help();
    assert!(
        help.len() > 20,
        "the help parsed to too few groups: {help:?}"
    );
    assert!(help.contains("image"), "the help lost `image`: {help:?}");
    let doc = groups_of_doc();
    let missing: Vec<_> = help.difference(&doc).collect();
    let extra: Vec<_> = doc.difference(&help).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "docs/cli.md misses {missing:?} and names {extra:?} that `taw --help` does not list"
    );
}

/// Runs the built `taw` with a scratch home, so no config of the machine is read, and returns its
/// status, stdout and stderr.
fn run_taw(args: &[&str]) -> (i32, String, String) {
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path().to_path_buf();
    // A private tmux folder: whatever a broken test lets reach tmux finds no server of the machine.
    let tmux_tmp = home.join("tmux");
    std::fs::create_dir_all(&tmux_tmp).unwrap();
    let out = std::process::Command::new(common::taw_bin())
        .args(args)
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("TAW_CONFIG_DIR", home.join("taw"))
        .env("TMUX_TMPDIR", &tmux_tmp)
        .output()
        .expect("taw runs");
    (
        out.status.code().expect("taw ended by a status"),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn skill_flag_prints_what_the_skill_verb_prints() {
    // Stdout and status only: `taw --skill` skips config loading, so a broken config's warning on
    // stderr shows for `taw skill` alone.
    let (verb_code, verb_text, verb_err) = run_taw(&["skill"]);
    assert_eq!(verb_code, 0, "taw skill failed: {verb_err}");
    assert!(
        verb_text.starts_with("---"),
        "taw skill should print SKILL.md, got {verb_text:?}"
    );
    let (code, text, err) = run_taw(&["--skill"]);
    assert_eq!(code, 0, "taw --skill failed: {err}");
    assert_eq!(
        text, verb_text,
        "taw --skill must print what taw skill prints"
    );
    let (code, text, _) = run_taw(&["--pretty", "--skill"]);
    assert_eq!(code, 0);
    assert_eq!(text, verb_text, "--pretty must not alter the raw skill");
}

#[test]
fn root_help_holds_no_sentence_about_how_main_reads_the_line() {
    let (code, stdout, _) = run_taw(&["--help"]);
    assert_eq!(code, 0);
    assert!(
        stdout.contains("--skill"),
        "the root help lists --skill: {stdout}"
    );
    for words in ["Read by", "before the line is parsed", "clap refuses"] {
        assert!(
            !stdout.contains(words),
            "the root help tells how main reads the line ({words:?}): {stdout}"
        );
    }
}

#[test]
fn pretty_alone_is_still_a_usage_error() {
    let (code, stdout, stderr) = run_taw(&["--pretty"]);
    assert_eq!(code, 2, "stdout={stdout} stderr={stderr}");
    assert!(stdout.is_empty(), "nothing is printed on stdout: {stdout}");
    assert!(stderr.contains("Usage: taw"), "{stderr}");
}

#[test]
fn skill_flag_with_a_verb_is_refused() {
    // `config path` never talks to tmux, so a broken refusal runs it harmlessly.
    let (code, stdout, stderr) = run_taw(&["--skill", "config", "path"]);
    assert_eq!(code, 2, "stdout={stdout} stderr={stderr}");
    assert!(stdout.is_empty(), "nothing is printed on stdout: {stdout}");
    assert!(
        stderr.contains("--skill"),
        "the refusal names the flag: {stderr}"
    );
}

#[test]
fn root_help_ends_with_the_agent_line_and_a_verb_help_does_not() {
    for flag in ["--help", "-h"] {
        let (code, stdout, _) = run_taw(&[flag]);
        assert_eq!(code, 0);
        assert_eq!(
            stdout.trim_end().lines().last(),
            Some("Agent? Run: taw --skill"),
            "`taw {flag}` should end with the agent line"
        );
    }
    let (code, stdout, _) = run_taw(&["pane", "--help"]);
    assert_eq!(code, 0);
    assert!(
        !stdout.contains("Agent? Run"),
        "a verb's help has no agent line: {stdout}"
    );
}

#[test]
fn no_arguments_and_version_are_as_they_were() {
    let (code, stdout, stderr) = run_taw(&[]);
    assert_eq!(code, 2, "stdout={stdout} stderr={stderr}");
    assert!(stdout.is_empty(), "stdout={stdout}");
    assert!(stderr.contains("Usage: taw"), "{stderr}");
    let (code, stdout, _) = run_taw(&["--version"]);
    assert_eq!(code, 0);
    assert_eq!(stdout, format!("taw {}\n", env!("CARGO_PKG_VERSION")));
}

//! `[machines]` of `config.toml`: the names taw calls other machines by, and the ssh destination of
//! each, read in the order the file lists them. A `config.local.toml` beside it is read over it, as
//! the rest of the config is ([`crate::config::files`]): its machines come after the ones of
//! `config.toml`, and a name in both takes the local file's settings.
//!
//! The table is read on its own, in the way `taw sandbox` reads `[sandbox]`: whole. A line taw would
//! drop (a bad name, a destination that cannot be one, a key it does not know) makes
//! [`load_machines`] refuse the table, so that a machine is never run on half of what was written. The
//! words of each dropped line are made here, once, for `taw config check` to say as well.

use crate::config::files;
use crate::paths::Paths;

use super::Machine;

/// What [`parse`] found in the `[machines]` table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    /// The machines that are usable, in the order of the file.
    pub machines: Vec<Machine>,
    /// A line for each thing taw dropped, in the words `taw config check` uses.
    pub dropped: Vec<String>,
}

/// Why the machines cannot be told from `config.toml` and `config.local.toml`.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MachinesDoubt {
    /// The file does not load: why, on one line.
    #[error("config {file} could not be read ({why})")]
    NotLoaded { file: String, why: String },
    /// Its `[machines]` table has a line taw drops, in config check's words.
    #[error("config {file} has a line in [machines] taw drops ({line})")]
    Dropped { file: String, line: String },
}

/// The longest a machine's name may be.
const NAME_MAX: usize = 32;

/// Whether `name` can name a machine: lowercase letters, digits, `-` and `_`, starting with a letter,
/// at most 32 characters. It is what the headers, the toasts and `--machine` call the machine, and
/// it is the name of a file and of an ssh control socket, so nothing else gets through.
pub(crate) fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && name.len() <= NAME_MAX
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// `text` as one line a person reads: each control character is written out (a newline as `\n`, escape as
/// `\u{1b}`, any other as `\u{..}`), and every other character as it is. A name or a key is whatever the
/// file holds, and a raw escape sequence in a message would be run by the terminal that shows it.
fn shown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

pub(crate) fn bad_name(name: &str) -> String {
    let name = shown(name);
    format!(
        "machines.{name}: a machine's name is lowercase letters, digits, - and _, starting with a \
         letter, at most {NAME_MAX} characters"
    )
}

fn no_destination(name: &str) -> String {
    let name = shown(name);
    format!("machines.{name}: no ssh destination (what you type after ssh)")
}

fn dash_destination(name: &str) -> String {
    let name = shown(name);
    format!("machines.{name}: an ssh destination cannot start with -")
}

fn spaced_destination(name: &str) -> String {
    let name = shown(name);
    format!("machines.{name}: an ssh destination has no spaces")
}

pub(crate) fn same_destination(name: &str, other: &str, destination: &str) -> String {
    let (name, other) = (shown(name), shown(other));
    format!("machines.{name}: the same ssh destination as machines.{other} ({destination})")
}

fn neither(name: &str) -> String {
    let name = shown(name);
    format!("machines.{name}: an ssh destination (\"studio.local\") or a table with ssh and taw")
}

pub(crate) fn bad_taw(name: &str) -> String {
    let name = shown(name);
    format!("machines.{name}.taw: a path to taw on that machine, ~/ for its home")
}

fn unknown_key(name: &str, key: &str) -> String {
    let (name, key) = (shown(name), shown(key));
    format!("unknown config key: machines.{name}.{key}")
}

const NOT_A_TABLE: &str = "machines: a table of names and ssh destinations";

/// What is wrong with a destination, in the words of the dropped line, or `None` when it is one.
pub(crate) fn destination_fault(name: &str, destination: &str) -> Option<String> {
    if destination.is_empty() {
        Some(no_destination(name))
    } else if destination.starts_with('-') {
        Some(dash_destination(name))
    } else if destination
        .chars()
        .any(|c| c.is_whitespace() || c.is_control())
    {
        Some(spaced_destination(name))
    } else {
        None
    }
}

/// One entry of the table, read: the machine, when it can be used, and the lines dropped on the way.
fn read_entry(name: &str, value: &toml::Value) -> (Option<(String, Option<String>)>, Vec<String>) {
    use toml::Value;
    match value {
        Value::String(destination) => (Some((destination.clone(), None)), Vec::new()),
        Value::Table(table) => {
            let mut dropped = Vec::new();
            let mut ssh: Option<String> = None;
            let mut taw: Option<String> = None;
            let mut taw_bad = false;
            for (key, value) in table {
                match (key.as_str(), value) {
                    ("ssh", Value::String(destination)) => ssh = Some(destination.clone()),
                    ("taw", Value::String(path)) if !path.is_empty() => {
                        taw = Some(path.clone());
                    }
                    ("taw", _) => taw_bad = true,
                    // An `ssh` that is not a string is no destination at all.
                    ("ssh", _) => {}
                    (other, _) => dropped.push(unknown_key(name, other)),
                }
            }
            if taw_bad {
                dropped.push(bad_taw(name));
                return (None, dropped);
            }
            (Some((ssh.unwrap_or_default(), taw)), dropped)
        }
        _ => (None, vec![neither(name)]),
    }
}

/// Reads the `[machines]` table of a config file's text, and nothing else of it. A text that is not
/// TOML has no machines and drops nothing here: [`load_machines`] is the one that says it is not read.
pub fn parse(text: &str) -> Parsed {
    parse_all(&[text])
}

/// The names of the `[machines]` table of `text` in the order it writes them, which `toml::Table` (a
/// sorted map) does not keep: by where each is written, the span the parser gives it.
fn names_in_order(text: &str) -> Vec<String> {
    let Ok(document) = toml::de::DeTable::parse(text) else {
        return Vec::new();
    };
    let Some((_, table)) = document
        .get_ref()
        .iter()
        .find(|(key, _)| key.get_ref().as_ref() == "machines")
    else {
        return Vec::new();
    };
    let toml::de::DeValue::Table(entries) = table.get_ref() else {
        return Vec::new();
    };
    let mut entries: Vec<_> = entries.iter().collect();
    entries.sort_by_key(|(key, _)| key.span().start);
    entries
        .into_iter()
        .map(|(key, _)| key.get_ref().to_string())
        .collect()
}

/// Reads the `[machines]` table that the texts of the config files make, given in the order they
/// are read (`config.toml`'s, then `config.local.toml`'s), and nothing else of them. The table is
/// merged as the rest of the config is ([`files::merge`]): a name in both files takes the later
/// file's settings (key by key, when both give it a table). The order is the first file's, then the
/// names only a later file has, in that file's order. A text that is not TOML adds nothing and drops
/// nothing here: [`load_machines`] is the one that says it is not read.
pub fn parse_all(texts: &[&str]) -> Parsed {
    let mut machines: Option<toml::Value> = None;
    let mut order: Vec<String> = Vec::new();
    for text in texts {
        let text = crate::config::normalize_utf8_bom(text);
        let Ok(mut table) = toml::from_str::<toml::Table>(&text) else {
            continue;
        };
        let Some(value) = table.remove("machines") else {
            continue;
        };
        let names = names_in_order(&text);
        match (machines.as_mut(), value) {
            (Some(toml::Value::Table(merged)), toml::Value::Table(over)) => {
                order.extend(names.into_iter().filter(|name| !merged.contains_key(name)));
                files::merge(merged, over);
            }
            (_, value) => {
                order = names;
                machines = Some(value);
            }
        }
    }
    let Some(machines) = machines else {
        return Parsed::default();
    };
    let toml::Value::Table(mut entries) = machines else {
        return Parsed {
            machines: Vec::new(),
            dropped: vec![NOT_A_TABLE.to_string()],
        };
    };
    // Every name is read once, whatever the order found: one the spans missed goes last.
    order.retain(|name| entries.contains_key(name));
    let missed: Vec<String> = entries
        .keys()
        .filter(|name| !order.contains(name))
        .cloned()
        .collect();
    order.extend(missed);

    let mut parsed = Parsed::default();
    for name in order {
        let Some(value) = entries.remove(&name) else {
            continue;
        };
        if !valid_name(&name) {
            parsed.dropped.push(bad_name(&name));
            continue;
        }
        let (found, dropped) = read_entry(&name, &value);
        parsed.dropped.extend(dropped);
        let Some((ssh, taw)) = found else { continue };
        if let Some(fault) = destination_fault(&name, &ssh) {
            parsed.dropped.push(fault);
            continue;
        }
        if let Some(first) = parsed.machines.iter().find(|m| m.ssh == ssh) {
            parsed
                .dropped
                .push(same_destination(&name, &first.name, &ssh));
            continue;
        }
        parsed.machines.push(Machine { name, ssh, taw });
    }
    parsed
}

/// The machines of `config.toml` and `config.local.toml` ([`parse_all`]), in the order they list them;
/// none when neither file is there or has a `[machines]` table. Refused ([`MachinesDoubt`]) when taw
/// cannot tell which machines you listed: a file does not parse, or the table has a line taw drops.
pub fn load_machines(paths: &Paths) -> Result<Vec<Machine>, MachinesDoubt> {
    let mut texts = Vec::new();
    for path in files::in_order(paths) {
        let not_loaded = |why: String| MachinesDoubt::NotLoaded {
            file: files::word(&path),
            why: crate::config::one_line(&why),
        };
        // Only a file that is not there at all is no config; a link whose file is gone is one taw
        // cannot read.
        let raw = match files::read_strict(&path) {
            Ok(None) => continue,
            Ok(Some(raw)) => raw,
            Err(files::Unread::Gone(why) | files::Unread::Failed(why)) => {
                return Err(not_loaded(why));
            }
        };
        if let Err(err) = toml::from_str::<toml::Table>(&raw) {
            return Err(not_loaded(err.to_string()));
        }
        texts.push(raw);
    }
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    let parsed = parse_all(&texts);
    match parsed.dropped.into_iter().next() {
        Some(line) => Err(MachinesDoubt::Dropped {
            file: files::words(paths),
            line,
        }),
        None => Ok(parsed.machines),
    }
}

/// What one look at the config files saw, `config.toml`'s and then `config.local.toml`'s: for each, which file
/// it is (its inode), when it was last changed, how long it is and when its status last changed, or `None`
/// when it is not there (or cannot be looked at). The inode and the change time are there because a file
/// renamed into place from a copy that kept its modified time and length (`cp -p`,
/// `mv config.toml.bak config.toml`) is a change too, and no tool sets a change time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp([Option<Seen>; 2]);

/// The parts of a look at a file that are not nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Seen {
    modified: std::time::SystemTime,
    len: u64,
    inode: u64,
    changed: (i64, i64),
}

/// One look at the config files: a single metadata call for each, which follows a link.
pub fn stamp_of(paths: &Paths) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    Stamp(files::in_order(paths).map(|path| {
        std::fs::metadata(path).ok().and_then(|meta| {
            Some(Seen {
                modified: meta.modified().ok()?,
                len: meta.len(),
                inode: meta.ino(),
                changed: (meta.ctime(), meta.ctime_nsec()),
            })
        })
    }))
}

/// Notices that the config file changed, and waits for the change to settle: a file an editor is still writing
/// is not read until two looks in a row find it the same.
#[derive(Debug)]
pub struct ConfigWatch {
    /// The look at the file the machines now held were read from.
    read: Stamp,
    /// What `read` was before the last settled look took its place, for [`ConfigWatch::read_was_of`].
    before: Stamp,
    /// The look before this one.
    last: Stamp,
}

impl ConfigWatch {
    /// `first` is the look made before the machines were first read.
    pub fn new(first: Stamp) -> ConfigWatch {
        ConfigWatch {
            read: first,
            before: first,
            last: first,
        }
    }

    /// Takes in a look. `true` once for each change, when this look finds the file as the one before did: the
    /// file is to be read now.
    pub fn settled(&mut self, look: Stamp) -> bool {
        let settled = look != self.read && look == self.last;
        if settled {
            self.before = self.read;
            self.read = look;
        }
        self.last = look;
        settled
    }

    /// Whether the file read just now was the settled one: `after` is a look made after the read. When it is not
    /// (an editor began writing in between, and what was read may be half a file) the read is not to be used, and
    /// the change counts as not yet read: it is read again once the file has settled again.
    pub fn read_was_of(&mut self, after: Stamp) -> bool {
        if after == self.read {
            return true;
        }
        self.read = self.before;
        self.last = after;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Paths;

    fn machine(name: &str, ssh: &str, taw: Option<&str>) -> Machine {
        Machine {
            name: name.to_string(),
            ssh: ssh.to_string(),
            taw: taw.map(str::to_string),
        }
    }

    fn dropped_of(text: &str) -> Vec<String> {
        parse(text).dropped
    }

    #[test]
    fn the_short_form_and_the_long_form_are_the_same_setting() {
        let short = parse("[machines]\nstudio = \"studio.local\"\n");
        let long = parse("[machines.studio]\nssh = \"studio.local\"\n");
        assert_eq!(
            short.machines,
            vec![machine("studio", "studio.local", None)]
        );
        assert_eq!(short.machines, long.machines);
        assert!(short.dropped.is_empty() && long.dropped.is_empty());
    }

    #[test]
    fn the_long_form_carries_the_path_of_taw() {
        let got = parse("[machines.pi]\nssh = \"pi\"\ntaw = \"~/.local/bin/taw\"\n");
        assert_eq!(
            got.machines,
            vec![machine("pi", "pi", Some("~/.local/bin/taw"))]
        );
        assert!(got.dropped.is_empty());
    }

    #[test]
    fn the_order_of_the_table_is_the_order_of_the_file() {
        let got = parse(
            "[machines]\npi = \"pi\"\nstudio = \"studio.local\"\nattic = \"attic\"\n\
             [machines.zeta]\nssh = \"zeta\"\n",
        );
        let names: Vec<&str> = got.machines.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["pi", "studio", "attic", "zeta"]);
    }

    #[test]
    fn a_long_form_between_short_forms_keeps_its_place() {
        let got = parse(
            "[machines]\nzeta = \"z\"\n[machines.pi]\nssh = \"pi\"\n\n[machines.alpha]\nssh = \"a\"\n",
        );
        let names: Vec<&str> = got.machines.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["zeta", "pi", "alpha"]);
    }

    #[test]
    fn a_name_is_lowercase_letters_digits_dash_and_underscore_from_a_letter_up_to_32() {
        let says = |name: &str| {
            format!(
                "machines.{name}: a machine's name is lowercase letters, digits, - and _, \
                 starting with a letter, at most 32 characters"
            )
        };
        let thirty_three = "a".repeat(33);
        for bad in [
            "Studio",
            "2pi",
            "-x",
            "_x",
            "x.y",
            "x y",
            "pi\u{e9}",
            thirty_three.as_str(),
        ] {
            let text = format!("[machines]\n\"{bad}\" = \"host\"\n");
            let got = parse(&text);
            assert!(got.machines.is_empty(), "{bad} was kept");
            assert_eq!(got.dropped, vec![says(bad)], "{bad}");
        }
        let thirty_two = "a".repeat(32);
        for good in ["pi-2", "a_b", "p", thirty_two.as_str()] {
            let text = format!("[machines]\n\"{good}\" = \"host\"\n");
            let got = parse(&text);
            assert_eq!(got.machines, vec![machine(good, "host", None)], "{good}");
            assert!(got.dropped.is_empty(), "{good}");
        }
    }

    #[test]
    fn an_empty_destination_is_dropped() {
        let line = "machines.studio: no ssh destination (what you type after ssh)".to_string();
        for text in [
            "[machines]\nstudio = \"\"\n",
            "[machines.studio]\ntaw = \"~/bin/taw\"\n",
            "[machines.studio]\nssh = \"\"\n",
        ] {
            let got = parse(text);
            assert!(got.machines.is_empty(), "{text}");
            assert_eq!(got.dropped, vec![line.clone()], "{text}");
        }
    }

    #[test]
    fn a_destination_cannot_start_with_a_dash() {
        let got = parse("[machines]\nstudio = \"-oProxyCommand=x\"\n");
        assert!(got.machines.is_empty());
        assert_eq!(
            got.dropped,
            vec!["machines.studio: an ssh destination cannot start with -"]
        );
    }

    #[test]
    fn a_destination_with_a_space_or_a_control_character_is_dropped() {
        for dest in [
            "studio local",
            "studio\\tlocal",
            "studio\\u0007",
            "studio\\n",
            " studio",
        ] {
            let text = format!("[machines]\nstudio = \"{dest}\"\n");
            let got = parse(&text);
            assert!(got.machines.is_empty(), "{dest}");
            assert_eq!(
                got.dropped,
                vec!["machines.studio: an ssh destination has no spaces"],
                "{dest}"
            );
        }
    }

    #[test]
    fn the_later_of_two_machines_with_one_destination_is_dropped() {
        let got = parse("[machines]\nstudio = \"box.local\"\npi = \"pi\"\nattic = \"box.local\"\n");
        let names: Vec<&str> = got.machines.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["studio", "pi"]);
        assert_eq!(
            got.dropped,
            vec!["machines.attic: the same ssh destination as machines.studio (box.local)"]
        );
    }

    #[test]
    fn an_unknown_key_in_a_long_form_is_reported_and_the_machine_stays() {
        let got = parse("[machines.pi]\nssh = \"pi\"\nport = 22\n");
        assert_eq!(got.machines, vec![machine("pi", "pi", None)]);
        assert_eq!(got.dropped, vec!["unknown config key: machines.pi.port"]);
    }

    const BAD_NAME_WORDS: &str = "a machine's name is lowercase letters, digits, - and _, starting \
                                  with a letter, at most 32 characters";

    #[test]
    fn a_name_or_key_with_a_control_character_is_shown_escaped_in_the_dropped_line() {
        let got = dropped_of("[machines]\n\"pi\\n2\" = \"x\"\n");
        assert_eq!(got, vec![format!("machines.pi\\n2: {BAD_NAME_WORDS}")]);
        let got = dropped_of("[machines]\n\"x\\u001b[2J\" = \"x\"\n");
        assert_eq!(
            got,
            vec![format!("machines.x\\u{{1b}}[2J: {BAD_NAME_WORDS}")]
        );
        let got = dropped_of("[machines]\n\"a\\tb\\rc\" = \"x\"\n");
        assert_eq!(
            got,
            vec![format!("machines.a\\u{{9}}b\\u{{d}}c: {BAD_NAME_WORDS}")]
        );
        let got = dropped_of("[machines.pi]\nssh = \"pi\"\n\"k\\ney\" = 1\n\"k\\u001bz\" = 2\n");
        assert_eq!(
            got,
            vec![
                "unknown config key: machines.pi.k\\ney",
                "unknown config key: machines.pi.k\\u{1b}z"
            ]
        );
        // Everything else is shown as written, accents and symbols included.
        let got = dropped_of("[machines]\n\"Caf\u{e9} \u{2603}\" = \"x\"\n");
        assert_eq!(
            got,
            vec![format!("machines.Caf\u{e9} \u{2603}: {BAD_NAME_WORDS}")]
        );
    }

    #[test]
    fn the_doubt_says_a_control_character_escaped_too() {
        let (_dir, paths) = paths_with(Some("[machines]\n\"pi\\n2\" = \"x\"\n"));
        let said = load_machines(&paths).unwrap_err().to_string();
        assert!(
            said.ends_with(&format!("(machines.pi\\n2: {BAD_NAME_WORDS})")),
            "{said}"
        );
        assert!(!said.contains('\n'), "{said:?}");
    }

    #[test]
    fn a_value_that_is_neither_a_string_nor_a_table_is_dropped() {
        for value in ["3", "true", "[\"a\", \"b\"]", "1.5"] {
            let text = format!("[machines]\nstudio = {value}\n");
            let got = parse(&text);
            assert!(got.machines.is_empty(), "{value}");
            assert_eq!(
                got.dropped,
                vec![
                    "machines.studio: an ssh destination (\"studio.local\") or a table with ssh and taw"
                ],
                "{value}"
            );
        }
    }

    #[test]
    fn a_taw_that_is_not_a_non_empty_string_drops_the_machine() {
        for value in ["\"\"", "3", "[\"x\"]"] {
            let text = format!("[machines.pi]\nssh = \"pi\"\ntaw = {value}\n");
            let got = parse(&text);
            assert!(got.machines.is_empty(), "{value}");
            assert_eq!(
                got.dropped,
                vec!["machines.pi.taw: a path to taw on that machine, ~/ for its home"],
                "{value}"
            );
        }
    }

    #[test]
    fn machines_that_is_not_a_table_is_dropped() {
        let got = parse("machines = \"studio.local\"\n");
        assert!(got.machines.is_empty());
        assert_eq!(
            got.dropped,
            vec!["machines: a table of names and ssh destinations"]
        );
    }

    #[test]
    fn a_file_without_the_table_has_no_machines_and_drops_nothing() {
        let got = parse("[ui]\ntheme = \"dark\"\n");
        assert!(got.machines.is_empty() && got.dropped.is_empty());
        let got = parse("");
        assert!(got.machines.is_empty() && got.dropped.is_empty());
    }

    #[test]
    fn a_byte_order_mark_does_not_hide_the_table() {
        let got = parse("\u{feff}[machines]\nstudio = \"studio.local\"\n");
        assert_eq!(got.machines, vec![machine("studio", "studio.local", None)]);
    }

    #[test]
    fn the_other_tables_of_the_file_are_not_looked_at() {
        let got = parse("[remote]\nfoo = 1\n[server]\nbar = 2\n[machines]\npi = \"pi\"\n");
        assert_eq!(got.machines, vec![machine("pi", "pi", None)]);
        assert!(got.dropped.is_empty());
    }

    #[test]
    fn dropped_lines_come_in_the_order_of_the_file() {
        let got = dropped_of("[machines]\nBad = \"x\"\nstudio = \"\"\npi = \"-x\"\n");
        assert_eq!(got.len(), 3);
        assert!(got[0].starts_with("machines.Bad:"), "{got:?}");
        assert!(got[1].starts_with("machines.studio:"), "{got:?}");
        assert!(got[2].starts_with("machines.pi:"), "{got:?}");
    }

    fn paths_with(config: Option<&str>) -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config");
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&config_dir).unwrap();
        if let Some(text) = config {
            std::fs::write(config_dir.join("config.toml"), text).unwrap();
        }
        let paths = Paths::rooted_at(config_dir, state_dir);
        (dir, paths)
    }

    #[test]
    fn a_missing_file_or_table_loads_as_no_machines() {
        let (_dir, paths) = paths_with(None);
        assert_eq!(load_machines(&paths), Ok(vec![]));
        let (_dir, paths) = paths_with(Some("[ui]\ntheme = \"dark\"\n"));
        assert_eq!(load_machines(&paths), Ok(vec![]));
    }

    #[test]
    fn a_good_table_loads_in_order() {
        let (_dir, paths) = paths_with(Some(
            "[machines]\npi = \"pi\"\nstudio = \"studio.local\"\n[machines.attic]\nssh = \"a\"\ntaw = \"~/t\"\n",
        ));
        assert_eq!(
            load_machines(&paths),
            Ok(vec![
                machine("pi", "pi", None),
                machine("studio", "studio.local", None),
                machine("attic", "a", Some("~/t")),
            ])
        );
    }

    #[test]
    fn one_dropped_line_refuses_the_whole_table() {
        let (_dir, paths) =
            paths_with(Some("[machines]\nstudio = \"studio.local\"\nBad = \"x\"\n"));
        let file = paths.config_file.display().to_string();
        let file = match dirs::home_dir() {
            Some(home) => crate::session::naming::tilde(&paths.config_file, &home),
            None => file,
        };
        assert_eq!(
            load_machines(&paths),
            Err(MachinesDoubt::Dropped {
                file: file.clone(),
                line: "machines.Bad: a machine's name is lowercase letters, digits, - and _, \
                       starting with a letter, at most 32 characters"
                    .to_string()
            })
        );
        assert_eq!(
            load_machines(&paths).unwrap_err().to_string(),
            format!(
                "config {file} has a line in [machines] taw drops (machines.Bad: a machine's name \
                 is lowercase letters, digits, - and _, starting with a letter, at most 32 characters)"
            )
        );
    }

    #[test]
    fn a_file_that_does_not_parse_is_not_loaded() {
        let (_dir, paths) = paths_with(Some("[machines\nstudio = \"x\"\n"));
        match load_machines(&paths) {
            Err(MachinesDoubt::NotLoaded { why, .. }) => {
                assert!(!why.is_empty() && !why.contains('\n'), "{why:?}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_link_to_a_file_that_is_not_there_is_not_loaded() {
        let (dir, paths) = paths_with(None);
        std::os::unix::fs::symlink(dir.path().join("gone"), &paths.config_file).unwrap();
        assert!(matches!(
            load_machines(&paths),
            Err(MachinesDoubt::NotLoaded { .. })
        ));
    }

    fn names(parsed: &Parsed) -> Vec<&str> {
        parsed.machines.iter().map(|m| m.name.as_str()).collect()
    }

    /// The local file's machines come after the ones of `config.toml`, in its own order, and a name in
    /// both takes the local file's destination where `config.toml` had it.
    #[test]
    fn the_local_files_machines_come_after_and_a_name_in_both_is_the_local_files() {
        let got = parse_all(&[
            "[machines]\nzeta = \"z\"\npi = \"pi\"\nattic = \"attic\"\n",
            "[machines]\nden = \"den\"\npi = \"pi.lan\"\nbox = \"box\"\n",
        ]);
        assert!(got.dropped.is_empty(), "{:?}", got.dropped);
        assert_eq!(names(&got), ["zeta", "pi", "attic", "den", "box"]);
        assert_eq!(got.machines[1], machine("pi", "pi.lan", None));
    }

    /// Only the local file has `[machines]`, as when `config.toml` is kept in git: its machines are all
    /// there are, in its order.
    #[test]
    fn machines_in_the_local_file_alone_are_read_in_its_order() {
        let got = parse_all(&[
            "[ui]\ndepth = \"all\"\n",
            "[machines]\nstudio = \"studio.local\"\n[machines.pi]\nssh = \"pi\"\ntaw = \"~/t\"\n",
        ]);
        assert_eq!(
            got.machines,
            vec![
                machine("studio", "studio.local", None),
                machine("pi", "pi", Some("~/t"))
            ]
        );
    }

    /// A machine's table is merged key by key, as every table is: the local file can give a machine of
    /// `config.toml` the path of taw on it and nothing else.
    #[test]
    fn a_machines_table_in_both_files_is_merged_key_by_key() {
        let got = parse_all(&[
            "[machines.pi]\nssh = \"pi\"\n",
            "[machines.pi]\ntaw = \"~/bin/taw\"\n",
        ]);
        assert_eq!(got.machines, vec![machine("pi", "pi", Some("~/bin/taw"))]);
        assert!(got.dropped.is_empty());
    }

    /// Two machines of the two files with one destination are two machines of one table: the later is
    /// dropped, named with the one that has it.
    #[test]
    fn a_destination_of_config_toml_given_again_in_the_local_file_is_dropped() {
        let got = parse_all(&[
            "[machines]\nstudio = \"box.local\"\n",
            "[machines]\nattic = \"box.local\"\n",
        ]);
        assert_eq!(names(&got), ["studio"]);
        assert_eq!(
            got.dropped,
            vec!["machines.attic: the same ssh destination as machines.studio (box.local)"]
        );
    }

    /// A local file that is not TOML adds nothing here (the loader says it is not read), and one with no
    /// `[machines]` leaves the table of `config.toml` as it is.
    #[test]
    fn a_local_file_without_machines_leaves_config_tomls() {
        for local in ["[ui]\ndepth = \"all\"\n", "[machines\n", ""] {
            let got = parse_all(&["[machines]\npi = \"pi\"\n", local]);
            assert_eq!(got.machines, vec![machine("pi", "pi", None)], "{local}");
            assert!(got.dropped.is_empty(), "{local}");
        }
    }

    fn paths_with_both(shared: Option<&str>, local: &str) -> (tempfile::TempDir, Paths) {
        let (dir, paths) = paths_with(shared);
        std::fs::write(paths.local_config_file(), local).unwrap();
        (dir, paths)
    }

    #[test]
    fn the_machines_load_from_both_files() {
        let (_dir, paths) = paths_with_both(
            Some("[machines]\npi = \"pi\"\n"),
            "[machines]\nstudio = \"studio.local\"\n",
        );
        assert_eq!(
            load_machines(&paths),
            Ok(vec![
                machine("pi", "pi", None),
                machine("studio", "studio.local", None)
            ])
        );
        let (_dir, paths) = paths_with_both(None, "[machines]\nstudio = \"studio.local\"\n");
        assert_eq!(
            load_machines(&paths),
            Ok(vec![machine("studio", "studio.local", None)])
        );
    }

    /// A local file that does not parse is named as the file not read; a line dropped from the table the
    /// two files make names both, since either may hold it.
    #[test]
    fn a_doubt_about_the_local_file_names_it() {
        let (_dir, paths) = paths_with_both(Some("[machines]\npi = \"pi\"\n"), "[machines\n");
        match load_machines(&paths) {
            Err(MachinesDoubt::NotLoaded { file, .. }) => {
                assert_eq!(file, files::word(&paths.local_config_file()));
            }
            other => panic!("{other:?}"),
        }
        let (_dir, paths) = paths_with_both(
            Some("[machines]\npi = \"pi\"\n"),
            "[machines]\nBad = \"x\"\n",
        );
        let shared = files::word(&paths.config_file);
        let said = load_machines(&paths).unwrap_err().to_string();
        assert!(
            said.starts_with(&format!(
                "config {shared} and config.local.toml has a line in [machines] taw drops (machines.Bad: "
            )),
            "{said}"
        );
        // A local file that is a link to a file that is gone is a config taw cannot read.
        let (dir, paths) = paths_with(Some("[machines]\npi = \"pi\"\n"));
        std::os::unix::fs::symlink(dir.path().join("gone"), paths.local_config_file()).unwrap();
        assert!(matches!(
            load_machines(&paths),
            Err(MachinesDoubt::NotLoaded { .. })
        ));
    }

    /// The running app looks at the local file as at `config.toml`: writing it, changing it and
    /// removing it are each a change.
    #[test]
    fn the_look_at_the_files_sees_the_local_file_change() {
        let (_dir, paths) = paths_with(Some("[machines]\npi = \"pi\"\n"));
        let shared_only = stamp_of(&paths);
        std::fs::write(paths.local_config_file(), "a").unwrap();
        let with_local = stamp_of(&paths);
        assert_ne!(with_local, shared_only);
        std::fs::write(paths.local_config_file(), "ab").unwrap();
        assert_ne!(stamp_of(&paths), with_local);
        std::fs::remove_file(paths.local_config_file()).unwrap();
        assert_eq!(stamp_of(&paths), shared_only);
    }

    #[test]
    fn a_change_of_the_file_is_read_once_it_has_stayed_the_same_for_a_look() {
        let at = |secs: u64, len: u64| {
            Stamp([
                Some(Seen {
                    modified: std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs),
                    len,
                    inode: 7,
                    changed: (secs as i64, 0),
                }),
                None,
            ])
        };
        let mut watch = ConfigWatch::new(at(1, 10));
        assert!(!watch.settled(at(1, 10)), "nothing changed");
        assert!(!watch.settled(at(2, 12)), "a change is not read at once");
        assert!(
            !watch.settled(at(3, 15)),
            "a file still being written waits"
        );
        assert!(watch.settled(at(3, 15)), "the same twice in a row is read");
        assert!(!watch.settled(at(3, 15)), "and only once");
        assert!(
            !watch.settled(Stamp([None, None])),
            "a file that is gone waits one look"
        );
        assert!(
            watch.settled(Stamp([None, None])),
            "and is read as no machines"
        );
        assert!(
            !watch.settled(at(1, 10)),
            "a file back as it was first waits"
        );
        assert!(watch.settled(at(1, 10)), "and is read");
    }

    #[test]
    fn the_look_at_the_file_sees_a_change_of_its_length_and_its_absence() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::rooted_at(tmp.path().join("config"), tmp.path().join("state"));
        std::fs::create_dir_all(paths.config_file.parent().unwrap()).unwrap();
        let none = stamp_of(&paths);
        assert_eq!(none, Stamp([None, None]));
        std::fs::write(&paths.config_file, "a").unwrap();
        let one = stamp_of(&paths);
        assert_ne!(one, none);
        std::fs::write(&paths.config_file, "ab").unwrap();
        assert_ne!(stamp_of(&paths), one);
        std::fs::remove_file(&paths.config_file).unwrap();
        assert_eq!(stamp_of(&paths), none);
    }

    #[test]
    fn a_file_renamed_into_place_with_its_old_time_and_length_is_a_change() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::rooted_at(tmp.path().join("config"), tmp.path().join("state"));
        std::fs::create_dir_all(paths.config_file.parent().unwrap()).unwrap();
        std::fs::write(&paths.config_file, "a = 1\n").unwrap();
        let before = stamp_of(&paths);
        let modified = std::fs::metadata(&paths.config_file)
            .unwrap()
            .modified()
            .unwrap();
        // Another file of the same length, given the old modified time, renamed over the config.
        let copy = tmp.path().join("config.toml.bak");
        std::fs::write(&copy, "b = 2\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&copy)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        std::fs::rename(&copy, &paths.config_file).unwrap();
        assert_ne!(
            stamp_of(&paths),
            before,
            "a different file with the same modified time and length is noticed"
        );
    }

    #[test]
    fn a_read_made_while_the_file_was_changing_is_not_used_and_the_change_waits_to_settle_again() {
        let at = |secs: u64, len: u64| {
            Stamp([
                Some(Seen {
                    modified: std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs),
                    len,
                    inode: 7,
                    changed: (secs as i64, 0),
                }),
                None,
            ])
        };
        let mut watch = ConfigWatch::new(at(1, 10));
        assert!(!watch.settled(at(2, 12)));
        assert!(watch.settled(at(2, 12)), "settled: the file is read");
        assert!(
            !watch.read_was_of(at(2, 3)),
            "the file changed during the read: it is not used"
        );
        assert!(
            !watch.settled(at(2, 5)),
            "the file still changing waits: the change counts as not yet read"
        );
        assert!(
            watch.settled(at(2, 5)),
            "and is read once it stays the same"
        );
        assert!(
            watch.read_was_of(at(2, 5)),
            "a read the file did not change under is used"
        );
        assert!(!watch.settled(at(2, 5)), "and nothing is left to read");
    }
}

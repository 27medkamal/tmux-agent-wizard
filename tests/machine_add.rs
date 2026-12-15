//! `taw machine add` and `taw machine remove`: the config file is edited in place, with every comment and
//! line of it kept, and `taw machine list` shows the change. Nothing here runs ssh.

mod common;

use common::Server;
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;

fn config_path(server: &Server) -> std::path::PathBuf {
    server.config_dir().join("config.toml")
}

fn config(server: &Server) -> String {
    std::fs::read_to_string(config_path(server)).unwrap()
}

fn local_path(server: &Server) -> std::path::PathBuf {
    server.config_dir().join("config.local.toml")
}

fn local(server: &Server) -> String {
    std::fs::read_to_string(local_path(server)).unwrap()
}

fn listed(server: &Server) -> Vec<(String, String, Option<String>)> {
    let (code, stdout, stderr) = server.taw_raw(&["machine", "list"]);
    assert_eq!((code, stderr.as_str()), (0, ""), "{stdout}");
    let envelope: Value = serde_json::from_str(&stdout).unwrap();
    envelope["result"]["machines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["name"].as_str().unwrap().to_string(),
                m["destination"].as_str().unwrap().to_string(),
                m["taw"].as_str().map(str::to_string),
            )
        })
        .collect()
}

fn envelope(stdout: &str) -> Value {
    serde_json::from_str(stdout).unwrap_or_else(|err| panic!("{err}: {stdout}"))
}

#[test]
fn a_machine_is_added_listed_and_removed_with_the_file_kept_as_it_was() {
    let server = Server::start();
    let original = "# my config\n[theme]\n# a comment\nname = \"x\"\n\n# machines:\n[machines]\n# studio = \"studio.local\"\npi = \"pi\"\n\n[plugins]\nx = 1\n";
    server.write_config(original);

    let (code, stdout, stderr) = server.taw_raw(&["machine", "add", "studio", "studio.local"]);
    assert_eq!((code, stderr.as_str()), (0, ""), "{stdout}");
    let got = envelope(&stdout);
    assert_eq!(got["id"], "cli:machine:add", "{stdout}");
    assert_eq!(got["result"]["type"], "machine_added", "{stdout}");
    assert_eq!(got["result"]["machine"]["name"], "studio", "{stdout}");
    assert_eq!(
        got["result"]["note"], "A running app picks this up within a couple of seconds.",
        "{stdout}"
    );
    assert_eq!(
        config(&server),
        original.replace("pi = \"pi\"\n", "pi = \"pi\"\nstudio = \"studio.local\"\n")
    );

    let (code, stdout, stderr) = server.taw_raw(&[
        "machine",
        "add",
        "den",
        "me@den",
        "--taw",
        "~/.local/bin/taw",
    ]);
    assert_eq!((code, stderr.as_str()), (0, ""), "{stdout}");
    assert_eq!(
        listed(&server),
        [
            ("pi".to_string(), "pi".to_string(), None),
            ("studio".to_string(), "studio.local".to_string(), None),
            (
                "den".to_string(),
                "me@den".to_string(),
                Some("~/.local/bin/taw".to_string())
            ),
        ]
    );
    assert!(
        config(&server)
            .contains("\n[machines.den]\nssh = \"me@den\"\ntaw = \"~/.local/bin/taw\"\n")
    );

    for name in ["den", "studio"] {
        let (code, stdout, stderr) = server.taw_raw(&["machine", "remove", name]);
        assert_eq!((code, stderr.as_str()), (0, ""), "{stdout}");
        let got = envelope(&stdout);
        assert_eq!(got["id"], "cli:machine:remove", "{stdout}");
        assert_eq!(got["result"]["type"], "machine_removed", "{stdout}");
        assert_eq!(got["result"]["removed"], name, "{stdout}");
    }
    assert_eq!(config(&server), original);
    assert_eq!(
        listed(&server),
        [("pi".to_string(), "pi".to_string(), None)]
    );
}

#[test]
fn a_missing_config_is_made_with_just_the_table() {
    let server = Server::start();
    assert!(!config_path(&server).exists());
    let (code, stdout, stderr) = server.taw_raw(&["machine", "add", "pi", "pi"]);
    assert_eq!((code, stderr.as_str()), (0, ""), "{stdout}");
    assert_eq!(config(&server), "[machines]\npi = \"pi\"\n");
    assert_eq!(listed(&server).len(), 1);
}

#[test]
fn a_name_already_listed_and_a_name_not_listed_are_errors_that_leave_the_file_alone() {
    let server = Server::start();
    let original = "[machines]\npi = \"pi\"\n";
    server.write_config(original);

    let (code, stdout, _) = server.taw_raw(&["machine", "add", "pi", "elsewhere"]);
    assert_ne!(code, 0, "{stdout}");
    let got = envelope(&stdout);
    assert_eq!(
        got["error"]["message"], "a machine named pi is already listed",
        "{stdout}"
    );

    let (code, stdout, _) = server.taw_raw(&["machine", "add", "Bad", "h"]);
    assert_ne!(code, 0, "{stdout}");
    assert!(
        envelope(&stdout)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("lowercase letters"),
        "{stdout}"
    );

    let (code, stdout, _) = server.taw_raw(&["machine", "remove", "den"]);
    assert_ne!(code, 0, "{stdout}");
    assert_eq!(
        envelope(&stdout)["error"]["message"],
        "no machine named den is listed",
        "{stdout}"
    );
    assert_eq!(config(&server), original);
}

#[test]
fn a_config_that_does_not_parse_is_not_touched() {
    let server = Server::start();
    let original = "[machines\npi = \n";
    server.write_config(original);
    let (code, stdout, _) = server.taw_raw(&["machine", "add", "den", "den"]);
    assert_ne!(code, 0, "{stdout}");
    assert_eq!(config(&server), original);
}

#[test]
fn a_config_that_is_a_link_stays_a_link_and_keeps_its_permissions() {
    let server = Server::start();
    let real = server.work_dir().join("dotfiles-config.toml");
    std::fs::write(&real, "# kept\n").unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::os::unix::fs::symlink(&real, config_path(&server)).unwrap();

    let (code, stdout, stderr) = server.taw_raw(&["machine", "add", "pi", "pi"]);
    assert_eq!((code, stderr.as_str()), (0, ""), "{stdout}");
    assert!(
        std::fs::symlink_metadata(config_path(&server))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read_to_string(&real).unwrap(),
        "# kept\n\n[machines]\npi = \"pi\"\n"
    );
    assert_eq!(
        std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
        0o644
    );
}

/// With a `config.local.toml` there, as when `config.toml` is kept in git, a machine is added to the local
/// file and `config.toml` is not touched; the list is the machines of both, `config.toml`'s first; and a
/// machine is removed from the file that lists it.
#[test]
fn a_machine_goes_into_the_local_file_when_there_is_one_and_config_toml_is_left_alone() {
    let server = Server::start();
    let shared = "# kept in git\n[machines]\npi = \"pi\"\n";
    server.write_config(shared);
    server.write_local_config("# this machine only\n");

    let (code, stdout, stderr) = server.taw_raw(&["machine", "add", "studio", "studio.local"]);
    assert_eq!((code, stderr.as_str()), (0, ""), "{stdout}");
    let got = envelope(&stdout);
    assert!(
        got["result"]["config"]
            .as_str()
            .unwrap()
            .ends_with("/config.local.toml"),
        "{stdout}"
    );
    assert_eq!(
        local(&server),
        "# this machine only\n\n[machines]\nstudio = \"studio.local\"\n"
    );
    assert_eq!(config(&server), shared, "config.toml is not touched");
    assert_eq!(
        listed(&server),
        [
            ("pi".to_string(), "pi".to_string(), None),
            ("studio".to_string(), "studio.local".to_string(), None),
        ]
    );

    let (code, stdout, stderr) = server.taw_raw(&["machine", "remove", "studio"]);
    assert_eq!((code, stderr.as_str()), (0, ""), "{stdout}");
    assert!(
        envelope(&stdout)["result"]["config"]
            .as_str()
            .unwrap()
            .ends_with("/config.local.toml"),
        "{stdout}"
    );
    assert_eq!(local(&server), "# this machine only\n\n[machines]\n");
    assert_eq!(config(&server), shared, "config.toml is not touched");

    let (code, stdout, stderr) = server.taw_raw(&["machine", "remove", "pi"]);
    assert_eq!((code, stderr.as_str()), (0, ""), "{stdout}");
    assert_eq!(config(&server), "# kept in git\n[machines]\n");
    assert!(listed(&server).is_empty());
}

/// A name `config.toml` lists is refused in the local file, naming the file that lists it, and a
/// destination a machine of `config.toml` has is refused too: neither file changes.
#[test]
fn a_name_or_destination_of_config_toml_is_refused_in_the_local_file() {
    let server = Server::start();
    let shared = "[machines]\npi = \"pi\"\n";
    server.write_config(shared);
    server.write_local_config("");

    let (code, stdout, _) = server.taw_raw(&["machine", "add", "pi", "elsewhere"]);
    assert_ne!(code, 0, "{stdout}");
    let said = envelope(&stdout)["error"]["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        said.starts_with("a machine named pi is already listed in ")
            && said.ends_with("/config.toml"),
        "{stdout}"
    );

    let (code, stdout, _) = server.taw_raw(&["machine", "add", "berry", "pi"]);
    assert_ne!(code, 0, "{stdout}");
    assert_eq!(
        envelope(&stdout)["error"]["message"],
        "machines.berry: the same ssh destination as machines.pi (pi)",
        "{stdout}"
    );
    assert_eq!(config(&server), shared);
    assert_eq!(local(&server), "");
}

/// A machine listed in both files is one machine (the local file's settings over `config.toml`'s), and
/// removing it takes it out of both.
#[test]
fn a_machine_in_both_files_is_removed_from_both() {
    let server = Server::start();
    server.write_config("[machines.pi]\nssh = \"pi\"\n");
    server.write_local_config("[machines.pi]\ntaw = \"~/bin/taw\"\n");
    assert_eq!(
        listed(&server),
        [(
            "pi".to_string(),
            "pi".to_string(),
            Some("~/bin/taw".to_string())
        )]
    );
    // A machine goes into the local file beside a table there that only finishes config.toml's pi.
    let (code, stdout, stderr) = server.taw_raw(&["machine", "add", "studio", "studio.local"]);
    assert_eq!((code, stderr.as_str()), (0, ""), "{stdout}");
    assert_eq!(config(&server), "[machines.pi]\nssh = \"pi\"\n");
    assert_eq!(
        listed(&server),
        [
            (
                "pi".to_string(),
                "pi".to_string(),
                Some("~/bin/taw".to_string())
            ),
            ("studio".to_string(), "studio.local".to_string(), None),
        ]
    );

    let (code, stdout, stderr) = server.taw_raw(&["machine", "remove", "pi"]);
    assert_eq!((code, stderr.as_str()), (0, ""), "{stdout}");
    let result = &envelope(&stdout)["result"];
    let said = result["config"].as_str().unwrap().to_string();
    assert!(
        said.contains("/config.toml and ") && said.ends_with("/config.local.toml"),
        "both files are named: {stdout}"
    );
    let files: Vec<&str> = result["configs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file.as_str().unwrap())
        .collect();
    assert!(
        files.len() == 2
            && files[0].ends_with("/config.toml")
            && files[1].ends_with("/config.local.toml"),
        "each file written is listed, config.toml first: {stdout}"
    );
    assert_eq!(config(&server), "");
    assert!(!local(&server).contains("pi"), "{}", local(&server));
    assert_eq!(
        listed(&server),
        [("studio".to_string(), "studio.local".to_string(), None)]
    );
}

/// A remove writes the local file first, so a `config.toml` it then cannot write keeps its machine, and
/// the error says the local file has already lost it.
#[test]
fn a_remove_that_cannot_write_config_toml_says_the_local_file_already_lost_the_machine() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    let shared = "[machines]\npi = \"pi\"\n";
    let locked = tempfile::tempdir().unwrap();
    let target = locked.path().join("config.toml");
    std::fs::write(&target, shared).unwrap();
    std::os::unix::fs::symlink(&target, config_path(&server)).unwrap();
    server.write_local_config("[machines.pi]\ntaw = \"~/bin/taw\"\n");
    std::fs::set_permissions(locked.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let (code, stdout, _) = server.taw_raw(&["machine", "remove", "pi"]);
    std::fs::set_permissions(locked.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_ne!(code, 0, "{stdout}");
    let said = envelope(&stdout)["error"]["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        said.contains("could not be written") && said.contains("; pi is already out of "),
        "{said}"
    );
    assert!(said.ends_with("/config.local.toml"), "{said}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), shared);
    assert!(!local(&server).contains("pi"), "{}", local(&server));
}

/// A local file that does not parse is named, and nothing is added to either file.
#[test]
fn a_local_file_that_does_not_parse_is_named_and_nothing_is_added() {
    let server = Server::start();
    let shared = "[machines]\npi = \"pi\"\n";
    server.write_config(shared);
    server.write_local_config("[machines\n");
    let (code, stdout, _) = server.taw_raw(&["machine", "add", "den", "den"]);
    assert_ne!(code, 0, "{stdout}");
    let said = envelope(&stdout)["error"]["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        said.contains("/config.local.toml does not parse, so it is left as it is ("),
        "{stdout}"
    );
    assert_eq!(config(&server), shared);
    assert_eq!(local(&server), "[machines\n");
}

//! The crates of the workspace and what they depend on are as "Crate structure"
//! in `docs/architecture.md` says.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

const PREFIX: &str = "netanvil-";

/// Crates that `cargo build` and `cargo test` leave out, with the reason. CI has
/// to deal with them separately, so there should be few.
const NOT_BY_DEFAULT: &[(&str, &str)] = &[
    ("plugin-lua54", "cannot be linked together with LuaJIT"),
    ("plugin-v8", "V8 is large, and is downloaded ready-made"),
    ("plugin-python", "needs Python 3.12 or later, also to run"),
];

/// Crates that everything else is built on. All their libraries are documented.
const AT_THE_BOTTOM: [&str; 3] = ["clock", "topology", "types"];

type Names = BTreeSet<String>;
/// Each name with others.
type Relation = BTreeMap<String, Names>;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(file: &str) -> String {
    let path = root().join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

struct Workspace {
    /// The direct dependencies of each crate, optional ones and those for the
    /// build included, those of tests not. These have their full names, as there
    /// is a library with the name `http`, too.
    dependencies: Relation,
    /// What is built without `-p`.
    default_members: Names,
}

/// How the documentation names a crate of the workspace.
fn short(name: &str) -> String {
    name.strip_prefix(PREFIX).unwrap_or(name).into()
}

/// What cargo knows about the workspace.
fn metadata() -> serde_json::Value {
    let cargo = std::env::var_os("CARGO").unwrap_or("cargo".into());
    let output = Command::new(cargo)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(root())
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "cargo metadata: {error}");
    serde_json::from_slice(&output.stdout).unwrap()
}

impl Workspace {
    fn load() -> Self {
        Self::from_metadata(&metadata())
    }

    fn from_metadata(metadata: &serde_json::Value) -> Self {
        let text = |value: &serde_json::Value| value.as_str().unwrap().to_string();
        let default_ids: Names = metadata["workspace_default_members"]
            .as_array()
            .unwrap()
            .iter()
            .map(text)
            .collect();
        let mut this = Self {
            dependencies: Relation::new(),
            default_members: Names::new(),
        };
        for package in metadata["packages"].as_array().unwrap() {
            let name = text(&package["name"]);
            assert!(name.starts_with(PREFIX), "{name} has no {PREFIX} in front");
            if default_ids.contains(&text(&package["id"])) {
                this.default_members.insert(short(&name));
            }
            let dependencies = package["dependencies"].as_array().unwrap().iter();
            let used = dependencies
                .filter(|dependency| dependency["kind"] != "dev")
                .map(|dependency| text(&dependency["name"]));
            this.dependencies.insert(short(&name), used.collect());
        }
        this
    }

    fn members(&self) -> Names {
        self.dependencies.keys().cloned().collect()
    }
}

/// The part of a document between a heading and the next one.
fn section<'a>(text: &'a str, heading: &str) -> &'a str {
    let start = text.find(&format!("\n{heading}\n"));
    let below = &text[start.unwrap_or_else(|| panic!("no {heading}")) + heading.len() + 2..];
    let ends = ["\n## ", "\n### "].map(|heading| below.find(heading));
    &below[..ends.into_iter().flatten().min().unwrap_or(below.len())]
}

/// What is in backticks.
fn quoted(text: &str) -> Vec<String> {
    text.split('`')
        .skip(1)
        .step_by(2)
        .map(String::from)
        .collect()
}

/// Each name in the first column of a table with all names in the second one.
struct Table {
    title: String,
    rows: Relation,
}

/// All tables of a section. In the second column, `nothing` and `every crate` have
/// their meaning. Problems go to `found`.
fn tables(section: &str, members: &Names, found: &mut Vec<String>) -> Vec<Table> {
    let mut tables: Vec<Table> = Vec::new();
    let mut in_table = false;
    let mut lines = section.lines();
    while let Some(line) = lines.next() {
        let line = line.trim();
        if !line.starts_with('|') {
            in_table = false;
            continue;
        }
        let cells: Vec<_> = line.trim_matches('|').split('|').map(str::trim).collect();
        let [first, second] = cells[..] else {
            found.push(format!("this row does not have two columns: {line}"));
            continue;
        };
        if !in_table
            && lines
                .clone()
                .next()
                .is_some_and(|l| l.trim().starts_with("|--"))
        {
            lines.next();
            in_table = true;
            let title = first.split(" (").next().unwrap().into();
            let rows = Relation::new();
            tables.push(Table { title, rows });
            continue;
        }
        let Some(table) = tables.last_mut().filter(|_| in_table) else {
            found.push(format!("this row belongs to no table: {line}"));
            continue;
        };
        let (names, mut others) = (quoted(first), Names::from_iter(quoted(second)));
        match second {
            "nothing" => {}
            "every crate" => others.clone_from(members),
            _ if !others.is_empty() => {}
            _ => found.push(format!("this row has nothing in its second column: {line}")),
        }
        if names.is_empty() {
            found.push(format!("this row has nothing in its first column: {line}"));
        }
        for name in names {
            if table.rows.insert(name.clone(), others.clone()).is_some() {
                found.push(format!("{name} is twice in the table \"{}\"", table.title));
            }
        }
    }
    tables
}

/// What to do about names that should be those of the crates.
fn compare_members(members: &Names, names: &Names, place: &str) -> Vec<String> {
    let differing = members.symmetric_difference(names);
    let describe = |name| match members.contains(name) {
        true => format!("{name} is missing in {place}"),
        false => format!("{name} is no crate of the workspace, but is in {place}"),
    };
    differing.map(describe).collect()
}

/// Every difference between the crates and `docs/architecture.md`, which has to have
/// the complete libraries of the crates `at_the_bottom`.
fn differences(workspace: &Workspace, documentation: &str, at_the_bottom: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    let members = workspace.members();
    let section = section(documentation, "## Crate structure");
    let listed = section
        .lines()
        .filter_map(|line| line.strip_prefix(PREFIX)?.split(' ').next())
        .map(String::from);
    found.extend(compare_members(
        &members,
        &listed.collect(),
        "the list of crates",
    ));

    let mut tables = tables(section, &members, &mut found);
    let mut take = |title: &str| match tables.iter().position(|t| t.title == title) {
        Some(at) => tables.remove(at).rows,
        None => panic!("no table \"{title}\""),
    };
    // Which crates a crate may use, who may use a library, and all libraries of a
    // crate.
    let (allowed, users, complete) = (take("Crates"), take("Library"), take("Crate"));
    let others = tables.iter().map(|t| &t.title);
    found.extend(others.map(|title| format!("there is an unknown table \"{title}\"")));

    let rows = allowed.keys().cloned().collect();
    let place = "the table of dependencies";
    found.extend(compare_members(&members, &rows, place));
    let mentioned = allowed.values().chain(users.values()).flatten();
    let mentioned: Names = mentioned.chain(complete.keys()).cloned().collect();
    let unknown = mentioned.difference(&members);
    found.extend(unknown.map(|name| format!("{name} is no crate, but is in a table")));

    let bottom: Names = at_the_bottom.iter().map(|name| name.to_string()).collect();
    let rows: Names = complete.keys().cloned().collect();
    for name in bottom.symmetric_difference(&rows) {
        let problem = match rows.contains(name) {
            true => "should have no row",
            false => "has no row",
        };
        found.push(format!("{name} {problem} in the table of all libraries"));
    }

    let mut without_row = Relation::new();
    for (name, dependencies) in &workspace.dependencies {
        for dependency in dependencies {
            let is_allowed = match dependency.strip_prefix(PREFIX) {
                // Without a row, the crate was reported above.
                Some(other) => allowed.get(name).is_none_or(|a| a.contains(other)),
                None => match users.get(dependency) {
                    Some(users) => users.contains(name),
                    None => {
                        let users = without_row.entry(dependency.clone()).or_default();
                        users.insert(name.clone());
                        true
                    }
                },
            };
            if !is_allowed {
                found.push(format!("{name} must not depend on {dependency}"));
            }
        }
        if let Some(complete) = complete.get(name) {
            let is_library = |d: &&String| !d.starts_with(PREFIX);
            let used = dependencies.iter().filter(is_library).cloned().collect();
            for library in complete.symmetric_difference(&used) {
                found.push(match used.contains(library) {
                    true => format!("{library} is not among the libraries of {name}"),
                    false => format!("{name} does not use {library} any more"),
                });
            }
        }
    }
    for (library, users) in without_row.iter().filter(|(_, users)| users.len() > 1) {
        let users: Vec<_> = users.iter().map(String::as_str).collect();
        let users = users.join(", ");
        found.push(format!(
            "{library} has no row, but is used by {users}; if every crate may use it, add it \
             to the last row of the table of libraries"
        ));
    }
    found
}

/// Fails with all differences between the workspace and this file.
fn assert_none(found: &[String], file: &str) {
    let found = found.join("\n");
    assert!(found.is_empty(), "{file} and the crates differ:\n{found}");
}

#[test]
fn crates_and_dependencies_are_as_documented() {
    let found = differences(
        &Workspace::load(),
        &read("docs/architecture.md"),
        &AT_THE_BOTTOM,
    );
    assert_none(&found, "docs/architecture.md, \"Crate structure\",");
}

/// Without that, nothing at all would build or test the crate.
#[test]
fn every_crate_is_a_member_of_the_workspace() {
    let entries = std::fs::read_dir(root().join("crates")).unwrap();
    let directories = entries
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.path().join("Cargo.toml").exists())
        .map(|entry| short(entry.file_name().to_str().unwrap()));
    let members = Workspace::load().members();
    let missing: Vec<_> = directories
        .filter(|name| !members.contains(name))
        .map(|name| format!("crates/{PREFIX}{name} is missing in `members`"))
        .collect();
    assert_none(&missing, "Cargo.toml");
}

/// A crate that is not a default member is not tested by `cargo test`.
#[test]
fn only_known_crates_are_left_out_by_default() {
    let workspace = Workspace::load();
    let mut found = Vec::new();
    for name in workspace.members() {
        let is_known = NOT_BY_DEFAULT.iter().any(|(known, _)| *known == name);
        let is_default = workspace.default_members.contains(&name);
        if is_known == is_default {
            found.push(match is_default {
                true => format!("{name} is in `default-members`, but in NOT_BY_DEFAULT, too"),
                false => format!("{name} is missing in `default-members`"),
            });
        }
    }
    assert_none(&found, "Cargo.toml");
}

/// `CLAUDE.md` describes the crates, too.
#[test]
fn claude_md_names_all_crates_and_no_others() {
    let text = read("CLAUDE.md");
    let list = section(&text, "### Crate Structure")
        .lines()
        .filter_map(|line| line.strip_prefix("- ")?.split_once(" — "));
    let named: Names = list
        .flat_map(|(names, _)| quoted(names))
        .map(|name| short(&name))
        .collect();
    let members = Workspace::load().members();
    let found = compare_members(&members, &named, "the list of crates");
    assert_none(&found, "CLAUDE.md");
}

/// Features that only tests may enable: helpers such as one that makes somebody
/// up who has shown no certificate, and the simulated clock.
const FOR_TESTS: [&str; 2] = ["testing", "sim"];

/// Every place that builds helpers for tests into something else than tests.
fn testing_outside_of_tests(metadata: &serde_json::Value) -> Vec<String> {
    let for_tests = |feature: &serde_json::Value| {
        let feature = feature.as_str().unwrap().rsplit('/').next()?;
        FOR_TESTS.into_iter().find(|name| *name == feature)
    };
    let mut found = Vec::new();
    for package in metadata["packages"].as_array().unwrap() {
        let of = package["name"].as_str().unwrap();
        for dependency in package["dependencies"].as_array().unwrap() {
            let mut features = dependency["features"].as_array().unwrap().iter();
            if dependency["kind"] == "dev" {
                continue;
            }
            if let Some(feature) = features.find_map(for_tests) {
                let name = dependency["name"].as_str().unwrap();
                found.push(format!("{of} always uses `{feature}` of {name}"));
            }
        }
        for (name, features) in package["features"].as_object().unwrap() {
            let mut features = features.as_array().unwrap().iter();
            if FOR_TESTS.contains(&name.as_str()) {
                continue;
            }
            if let Some(feature) = features.find_map(for_tests) {
                found.push(format!("the feature `{name}` of {of} includes `{feature}`"));
            }
        }
    }
    found
}

/// What a crate has with a feature for tests, nobody else may have.
#[test]
fn only_tests_have_the_helpers_for_tests() {
    let found = testing_outside_of_tests(&metadata());
    assert_none(&found, "`testing`");

    let workspace = |kind: serde_json::Value, dependency: &str, features: serde_json::Value| {
        let dependency = serde_json::json!({
            "name": "b", "kind": kind, "features": [dependency],
        });
        serde_json::json!({ "packages": [
            { "name": "a", "dependencies": [dependency], "features": features },
        ]})
    };
    let (none, null) = (serde_json::json!({}), serde_json::json!(null));
    let of_tests = serde_json::json!({ "testing": ["b/testing"] });
    let of_all = |feature: &str| serde_json::json!({ "default": [feature] });
    let by_default = ["the feature `default` of a includes `testing`"];
    for (metadata, expected) in [
        (workspace("dev".into(), "testing", of_tests), &[][..]),
        (workspace(null.clone(), "client", none.clone()), &[]),
        (
            workspace(null.clone(), "testing", none.clone()),
            &["a always uses `testing` of b"],
        ),
        (
            workspace("build".into(), "testing", none),
            &["a always uses `testing` of b"],
        ),
        (
            workspace(null.clone(), "client", of_all("testing")),
            &by_default,
        ),
        (
            workspace(null.clone(), "client", of_all("b?/testing")),
            &by_default,
        ),
        (
            workspace(null.clone(), "sim", serde_json::json!({})),
            &["a always uses `sim` of b"],
        ),
        (
            workspace(null, "client", of_all("b/sim")),
            &["the feature `default` of a includes `sim`"],
        ),
        (
            workspace(
                "dev".into(),
                "sim",
                serde_json::json!({ "testing": ["b/sim"] }),
            ),
            &[],
        ),
    ] {
        assert_eq!(testing_outside_of_tests(&metadata), expected);
    }
}

/// Crates whose code runs on the threads that send requests. Tests put such a
/// thread on a simulated clock, so the libraries of these crates may not ask the
/// system for the time or wait on it. Clippy denies the calls that their
/// `clippy.toml` lists.
const ON_THE_CLOCK: [&str; 7] = ["core", "dns", "http", "net", "redis", "tcp", "udp"];

/// A crate of which only one module is on the clock, with the file of that
/// module: the model of a target among the servers for tests, which listen on
/// real sockets and wait on the real clock.
const PARTLY_ON_THE_CLOCK: [(&str, &str); 1] = [("test-servers", "src/model.rs")];

/// The file of a crate that has to deny the real clock, if it is on the clock.
fn file_on_the_clock(name: &str) -> Option<&'static str> {
    let partly = PARTLY_ON_THE_CLOCK.iter().find(|(part, _)| *part == name);
    match partly {
        Some((_, file)) => Some(file),
        None => ON_THE_CLOCK.contains(&name).then_some("src/lib.rs"),
    }
}

/// What a crate lacks for clippy to deny the real clock in its library, and
/// nowhere else. `files` are its `clippy.toml`, which is the same as `rule` in
/// all of them, the file that is on the clock (`src/lib.rs` for a whole crate)
/// and its `Cargo.toml`.
fn real_clock_not_denied(rule: &str, files: [&str; 3]) -> Vec<&'static str> {
    let [own_rule, library, manifest] = files;
    let denied = "\n#![cfg_attr(not(test), deny(clippy::disallowed_methods))]\n";
    // Without that, every test that uses the real clock gets a warning.
    let allowed = "\n[lints.clippy]\ndisallowed_methods = \"allow\"\n";
    let mut found = Vec::new();
    if own_rule != rule {
        found.push("clippy.toml differs");
    }
    if !library.contains(denied) {
        found.push("what is on the clock does not deny the calls");
    }
    if !manifest.contains(allowed) {
        found.push("Cargo.toml does not allow the calls elsewhere");
    }
    found
}

#[test]
fn the_real_clock_is_denied_where_tests_simulate_it() {
    let rule = read("crates/netanvil-core/clippy.toml");
    assert!(rule.contains("\"std::time::Instant::now\""), "{rule}");
    let files = |name: &str, on_the_clock: &str| {
        let file = |file| root().join(format!("crates/{PREFIX}{name}/{file}"));
        ["clippy.toml", on_the_clock, "Cargo.toml"]
            .map(|name| std::fs::read_to_string(file(name)).unwrap_or_default())
    };
    let mut found = Vec::new();
    for (name, dependencies) in &Workspace::load().dependencies {
        if let Some(on_the_clock) = file_on_the_clock(name) {
            let files = files(name, on_the_clock);
            let missing = real_clock_not_denied(&rule, files.each_ref().map(|file| &**file));
            found.extend(missing.iter().map(|what| format!("{name}: {what}")));
        } else if dependencies.contains("netanvil-clock") {
            found.push(format!("{name} uses the clock: add it to ON_THE_CLOCK"));
        }
    }
    assert_none(&found, "crates/netanvil-core/clippy.toml");

    // A crate that is not on the clock has none of it.
    let files = files("types", "src/lib.rs");
    let missing = real_clock_not_denied(&rule, files.each_ref().map(|file| &**file));
    assert_eq!(missing.len(), 3, "{missing:?}");
}

/// The comparison itself, with a workspace of two crates.
#[test]
fn every_difference_is_found() {
    const DOCUMENTATION: &str = "\n## Crate structure\n\n\
        netanvil-a   The first.\n\
        netanvil-b   The second.\n\n\
        | Crates (`netanvil-`) | May depend on |\n|---|---|\n\
        | `a` | nothing |\n\
        | `b` | `a` |\n\n\
        | Library | Only for |\n|---|---|\n\
        | `flume` | `b` |\n\
        | `tokio` | `b` |\n\
        | `serde` | every crate |\n\n\
        | Crate | All its libraries |\n|---|---|\n\
        | `a` | `serde` |\n\n\
        ## Something else\n\n\
        netanvil-z   Not in the list.\n";
    let dependency = |name: &str| serde_json::json!({ "name": name, "kind": null });
    // What `a` and `b` use in addition to what is right.
    let check = |a: &[serde_json::Value], b: &[serde_json::Value], documentation: &str| {
        let with = |usual: &[&str], more: &[serde_json::Value]| -> Vec<_> {
            let usual = usual.iter().map(|name| dependency(name));
            usual.chain(more.iter().cloned()).collect()
        };
        let a = with(&["serde"], a);
        let b = with(&["netanvil-a", "serde", "tokio"], b);
        let metadata = serde_json::json!({
            "workspace_default_members": [],
            "packages": [
                { "id": "a", "name": "netanvil-a", "dependencies": a },
                { "id": "b", "name": "netanvil-b", "dependencies": b },
            ],
        });
        differences(&Workspace::from_metadata(&metadata), documentation, &["a"]).join("; ")
    };
    let none = "";
    const ADVICE: &str =
        "; if every crate may use it, add it to the last row of the table of libraries";
    assert_eq!(check(&[], &[], DOCUMENTATION), none);
    // The library `b` is not the crate `netanvil-b`, and only one crate uses it.
    assert_eq!(check(&[], &[dependency("b")], DOCUMENTATION), none);

    let of_kind = |kind: &str| serde_json::json!({ "name": "netanvil-b", "kind": kind });
    let optional = serde_json::json!({ "name": "netanvil-b", "kind": null, "optional": true });
    let forbidden = "a must not depend on netanvil-b";
    for (dependency, expected) in [
        (dependency("netanvil-b"), forbidden),
        (optional, forbidden),
        (of_kind("build"), forbidden),
        (of_kind("dev"), none),
        (
            dependency("tokio"),
            "a must not depend on tokio; tokio is not among the libraries of a",
        ),
        (dependency("ureq"), "ureq is not among the libraries of a"),
    ] {
        assert_eq!(check(&[dependency], &[], DOCUMENTATION), expected);
    }
    let ureq = [dependency("ureq")];
    assert_eq!(
        check(&ureq, &ureq, DOCUMENTATION),
        format!(
            "ureq is not among the libraries of a; ureq has no row, but is used by a, b{ADVICE}"
        )
    );

    for (from, to, expected) in [
        (
            "netanvil-b   The second.\n",
            "",
            "b is missing in the list of crates",
        ),
        (
            "| `b` | `a` |\n",
            "",
            "b is missing in the table of dependencies",
        ),
        (
            "netanvil-b   The",
            "netanvil-c   The third.\nnetanvil-b   The",
            "c is no crate of the workspace, but is in the list of crates",
        ),
        (
            "| `tokio` | `b` |",
            "| `tokio` | `b`, `c` |",
            "c is no crate, but is in a table",
        ),
        (
            "| `a` | `serde` |",
            "| `a` | `http`, `serde` |",
            "a does not use http any more",
        ),
        // Damage must not make a rule disappear.
        (
            "| `a` | `serde` |\n",
            "",
            "a has no row in the table of all libraries",
        ),
        (
            "| `a` | `serde` |\n",
            "| `a` | `serde` |\n| `b` | `serde`, `tokio` |\n",
            "b should have no row in the table of all libraries",
        ),
        ("| `a` | `serde` |", "  | `a` | `serde` |", none),
        (
            "| `tokio` | `b` |",
            "\n| `tokio` | `b` |",
            "this row belongs to no table: | `tokio` | `b` |; \
             this row belongs to no table: | `serde` | every crate |; \
             serde has no row, but is used by a, b{ADVICE}",
        ),
        (
            "| `serde` | every crate |\n",
            "",
            "serde has no row, but is used by a, b{ADVICE}",
        ),
        (
            "| `tokio` | `b` |",
            "| `tokio` | b |",
            "this row has nothing in its second column: | `tokio` | b |; \
             b must not depend on tokio",
        ),
        (
            "| `tokio` | `b` |",
            "| `flume` | `b` |",
            "flume is twice in the table \"Library\"",
        ),
        (
            "| `tokio` | `b` |",
            "| `tokio` | `b` | |",
            "this row does not have two columns: | `tokio` | `b` | |",
        ),
    ] {
        assert!(DOCUMENTATION.contains(from));
        let changed = DOCUMENTATION.replace(from, to);
        let expected = expected.replace("{ADVICE}", ADVICE);
        assert_eq!(check(&[], &[], &changed), expected);
    }

    // Without its row, a library is still not for everybody.
    let changed = DOCUMENTATION.replace("| `tokio` | `b` |\n", "");
    assert_eq!(
        check(&[dependency("tokio")], &[], &changed),
        format!(
            "tokio is not among the libraries of a; tokio has no row, but is used by a, b{ADVICE}"
        )
    );
}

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
];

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

impl Workspace {
    fn load() -> Self {
        let cargo = std::env::var_os("CARGO").unwrap_or("cargo".into());
        let output = Command::new(cargo)
            .args(["metadata", "--no-deps", "--format-version", "1"])
            .current_dir(root())
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "cargo metadata: {error}");
        Self::from_metadata(&serde_json::from_slice(&output.stdout).unwrap())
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

/// The part of a document below a heading.
fn section<'a>(text: &'a str, heading: &str) -> &'a str {
    let start = text.find(&format!("\n{heading}\n"));
    let below = &text[start.unwrap_or_else(|| panic!("no {heading}")) + heading.len() + 2..];
    &below[..below.find("\n## ").unwrap_or(below.len())]
}

/// What is in backticks.
fn quoted(text: &str) -> Vec<String> {
    text.split('`')
        .skip(1)
        .step_by(2)
        .map(String::from)
        .collect()
}

/// The table whose first column has this title, as pairs of a name in the first
/// column and all names in the second one.
fn table(section: &str, title: &str) -> Relation {
    let mut rows = section
        .lines()
        .skip_while(|line| !line.starts_with(&format!("| {title} ")))
        .take_while(|line| line.starts_with('|'))
        .skip(2);
    let mut table = Relation::new();
    for row in &mut rows {
        let cells: Vec<_> = row.trim_matches('|').split('|').collect();
        let [names, others] = cells[..] else {
            panic!("not two columns: {row}");
        };
        let (names, others) = (quoted(names), quoted(others));
        let is_clear = !others.is_empty() || row.ends_with("| nothing |");
        assert!(!names.is_empty() && is_clear, "without names: {row}");
        for name in names {
            let others = others.iter().cloned().collect();
            let twice = table.insert(name.clone(), others);
            assert!(twice.is_none(), "{name} is there twice");
        }
    }
    assert!(!table.is_empty(), "no table of {title}");
    table
}

/// Every difference between the crates and the documentation.
fn differences(workspace: &Workspace, documentation: &str) -> Vec<String> {
    let mut found = Vec::new();
    let members = workspace.members();
    let mut same_members = |what: &str, names: &Names| {
        for name in members.symmetric_difference(names) {
            let problem = match members.contains(name) {
                true => "is missing in",
                false => "does not exist, but is in",
            };
            found.push(format!("{name} {problem} {what}"));
        }
    };

    let section = section(documentation, "## Crate structure");
    let listed = section
        .lines()
        .filter_map(|line| line.strip_prefix(PREFIX)?.split(' ').next());
    same_members("the list of crates", &listed.map(String::from).collect());

    let allowed = table(section, "Crates");
    same_members(
        "the table of dependencies",
        &allowed.keys().cloned().collect(),
    );
    let libraries = table(section, "Library");

    let names = allowed.values().chain(libraries.values()).flatten();
    let unknown: Names = names.filter(|n| !members.contains(*n)).cloned().collect();
    found.extend(
        unknown
            .iter()
            .map(|n| format!("{n} is no crate, but in a table")),
    );

    for (name, dependencies) in &workspace.dependencies {
        for dependency in dependencies {
            let is_allowed = match dependency.strip_prefix(PREFIX) {
                // Without a row, the crate was reported above.
                Some(other) => allowed.get(name).is_none_or(|a| a.contains(other)),
                None => libraries.get(dependency).is_none_or(|a| a.contains(name)),
            };
            if !is_allowed {
                found.push(format!("{name} must not depend on {dependency}"));
            }
        }
    }
    found
}

#[test]
fn crates_and_dependencies_are_as_documented() {
    let found = differences(&Workspace::load(), &read("docs/architecture.md"));
    assert!(
        found.is_empty(),
        "see \"Crate structure\" in docs/architecture.md:\n{}",
        found.join("\n")
    );
}

/// A crate that is not a default member is not tested by `cargo test`.
#[test]
fn only_known_crates_are_left_out_by_default() {
    let workspace = Workspace::load();
    let members = workspace.members();
    let left_out: Names = members
        .difference(&workspace.default_members)
        .cloned()
        .collect();
    let known: Names = NOT_BY_DEFAULT.iter().map(|(n, _)| n.to_string()).collect();
    assert_eq!(left_out, known, "default-members in Cargo.toml");
}

/// `CLAUDE.md` describes crates, too, but does not have to be complete.
#[test]
fn claude_md_only_names_crates_that_exist() {
    let members = Workspace::load().members();
    let text = read("CLAUDE.md");
    let list = text.lines().filter(|line| line.starts_with("- `netanvil-"));
    let mut names = list
        .filter_map(|line| line.split_once(" — "))
        .flat_map(|(names, _)| quoted(names))
        .peekable();
    assert!(names.peek().is_some(), "no list of crates");
    let unknown: Vec<_> = names.filter(|n| !members.contains(&short(n))).collect();
    assert!(unknown.is_empty(), "{unknown:?}");
}

/// The comparison itself, with a workspace of two crates.
#[test]
fn every_difference_is_found() {
    const DOCUMENTATION: &str = "\n## Crate structure\n\n\
        netanvil-a   The first.\n\
        netanvil-b   The second.\n\n\
        | Crates | May depend on |\n|---|---|\n\
        | `a` | nothing |\n\
        | `b` | `a` |\n\n\
        | Library | Only for |\n|---|---|\n\
        | `tokio` | `b` |\n\n\
        ## Something else\n\n\
        netanvil-z   Not in the list.\n";
    let dependency = |name: &str| serde_json::json!({ "name": name, "kind": null });
    let check = |a: Vec<serde_json::Value>, b: Vec<serde_json::Value>, documentation: &str| {
        let metadata = serde_json::json!({
            "workspace_default_members": [],
            "packages": [
                { "id": "a", "name": "netanvil-a", "dependencies": a },
                { "id": "b", "name": "netanvil-b", "dependencies": b },
            ],
        });
        differences(&Workspace::from_metadata(&metadata), documentation).join("; ")
    };
    let use_a_and_tokio = || vec![dependency("netanvil-a"), dependency("tokio")];
    let none = "";
    assert_eq!(check(vec![], use_a_and_tokio(), DOCUMENTATION), none);
    // The library `b` is not the crate `netanvil-b`.
    let others = vec![dependency("serde"), dependency("b")];
    assert_eq!(check(others, vec![], DOCUMENTATION), none);

    for (dependency, expected) in [
        (dependency("netanvil-b"), "a must not depend on netanvil-b"),
        (dependency("tokio"), "a must not depend on tokio"),
        (
            serde_json::json!({ "name": "netanvil-b", "kind": null, "optional": true }),
            "a must not depend on netanvil-b",
        ),
        (
            serde_json::json!({ "name": "netanvil-b", "kind": "build" }),
            "a must not depend on netanvil-b",
        ),
        (
            serde_json::json!({ "name": "netanvil-b", "kind": "dev" }),
            none,
        ),
    ] {
        assert_eq!(check(vec![dependency], vec![], DOCUMENTATION), expected);
    }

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
            "c does not exist, but is in the list of crates",
        ),
        (
            "| `tokio` | `b` |",
            "| `tokio` | `b`, `c` |",
            "c is no crate, but in a table",
        ),
    ] {
        assert!(DOCUMENTATION.contains(from));
        let changed = DOCUMENTATION.replace(from, to);
        assert_eq!(check(vec![], use_a_and_tokio(), &changed), expected);
    }
}

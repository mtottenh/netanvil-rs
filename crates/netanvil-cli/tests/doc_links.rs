//! Relative links in all Markdown files of the repository lead to a file, and
//! those with a `#` to a heading in it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn markdown_files(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() && !path.is_symlink() {
            // Build output and what tools keep for themselves.
            if name != "target" && !name.starts_with('.') {
                markdown_files(&path, files);
            }
        } else if name.ends_with(".md") {
            files.push(path);
        }
    }
}

/// The lines that are not code, each with its number.
fn prose(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut in_code = false;
    text.lines().enumerate().filter_map(move |(i, line)| {
        let trimmed = line.trim_start();
        let is_fence = trimmed.starts_with("```") || trimmed.starts_with("~~~");
        in_code ^= is_fence;
        (!in_code && !is_fence).then_some((i + 1, line))
    })
}

/// A line without what is in backticks.
fn without_code(line: &str) -> String {
    line.split('`').step_by(2).collect::<Vec<_>>().join("``")
}

/// Targets of `[text](target)` and of `[name]: target`.
fn links(line: &str) -> Vec<&str> {
    let mut links = Vec::new();
    for (start, _) in line.match_indices("](") {
        let rest = &line[start + 2..];
        if let Some(end) = rest.find(')') {
            links.push(&rest[..end]);
        }
    }
    let trimmed = line.trim_start();
    if trimmed.starts_with('[') {
        if let Some((_, target)) = trimmed.split_once("]:") {
            links.push(target);
        }
    }
    // Without a title, and without the <> around names with spaces.
    links
        .into_iter()
        .filter_map(|link| link.split_whitespace().next())
        .map(|link| link.trim_matches(['<', '>']))
        .collect()
}

/// The names by which a `#` can refer to the headings, as GitHub makes them.
fn anchors(text: &str) -> Vec<String> {
    let mut seen = HashMap::new();
    let headings = prose(text).filter(|(_, line)| line.starts_with('#'));
    headings
        .map(|(_, line)| {
            let title = line.trim_start_matches('#').trim().to_lowercase();
            let slug: String = title
                .chars()
                .filter(|c| c.is_alphanumeric() || " -_".contains(*c))
                .map(|c| if c == ' ' { '-' } else { c })
                .collect();
            let count = seen.entry(slug.clone()).or_insert(0);
            *count += 1;
            match *count {
                1 => slug,
                n => format!("{slug}-{}", n - 1),
            }
        })
        .collect()
}

#[test]
fn relative_links_lead_somewhere() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    markdown_files(&root, &mut files);
    assert!(files.len() > 5, "{files:?}");

    let mut broken = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for (number, line) in prose(&text) {
            for link in links(&without_code(line)) {
                // http:, https: and mailto: are not relative.
                if link.split('/').next().unwrap_or_default().contains(':') {
                    continue;
                }
                let (path, anchor) = link.split_once('#').unwrap_or((link, ""));
                let target = match path {
                    "" => file.clone(),
                    path => file.parent().unwrap().join(path),
                };
                let name = file.strip_prefix(&root).unwrap().display();
                if !target.exists() {
                    broken.push(format!("{name}:{number}: {link}: no such file"));
                } else if !anchor.is_empty() && target.extension().is_some_and(|e| e == "md") {
                    let text = std::fs::read_to_string(&target).unwrap();
                    if !anchors(&text).iter().any(|a| a == anchor) {
                        broken.push(format!("{name}:{number}: {link}: no such heading"));
                    }
                }
            }
        }
    }
    broken.sort();
    assert!(
        broken.is_empty(),
        "{} broken links:\n{}\n",
        broken.len(),
        broken.join("\n")
    );
}

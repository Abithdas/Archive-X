//! Rule 5 of the migration plan: one writer per table. `OWNERSHIP.md` lists every table Rust code writes and the files that write it; this test finds the
//! writes in the source and compares them with the list, both ways, and checks that the running app (`ax-server`) does not call the write functions of the
//! libraries that are ported but not yet in charge of their tables.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Functions of the "not in the app" libraries that only read (or only compute), so `ax-server` may call them.
const READ_ONLY: [&str; 6] = [
    "ax_db::jobs::iso_from_unix",
    "ax_ai::persistence::get_investigation",
    "ax_ai::persistence::list_investigations",
    "ax_ai::persistence::list_chat_messages",
    "ax_ai::persistence::list_observations",
    "ax_ai::persistence::list_evidence_history",
];

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The text of every string literal in `source` (normal and raw), up to the first `#[cfg(test)]`: test modules write fixtures, the app does not run them.
fn string_literals(source: &str) -> String {
    let source = source.split("#[cfg(test)]").next().unwrap_or("");
    let b: Vec<char> = source.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == '/' && b.get(i + 1) == Some(&'/') {
            while i < b.len() && b[i] != '\n' {
                i += 1;
            }
        } else if c == '\'' {
            // a char literal such as '"' or '\"'; a lifetime has no closing quote nearby
            if b.get(i + 2) == Some(&'\'') {
                i += 3;
            } else if b.get(i + 1) == Some(&'\\') && b.get(i + 3) == Some(&'\'') {
                i += 4;
            } else {
                i += 1;
            }
        } else if c == 'r' && (b.get(i + 1) == Some(&'"') || b.get(i + 1) == Some(&'#')) && (i == 0 || !(b[i - 1].is_alphanumeric() || b[i - 1] == '_')) {
            let mut j = i + 1;
            let mut hashes = 0;
            while b.get(j) == Some(&'#') {
                hashes += 1;
                j += 1;
            }
            if b.get(j) != Some(&'"') {
                i += 1;
                continue;
            }
            j += 1;
            let close: String = std::iter::once('"').chain(std::iter::repeat_n('#', hashes)).collect();
            let rest: String = b[j..].iter().collect();
            let end = rest.find(&close).unwrap_or(rest.len());
            out.push_str(&rest[..end]);
            out.push(' ');
            i = j + rest[..end].chars().count() + close.chars().count();
        } else if c == '"' {
            i += 1;
            while i < b.len() && b[i] != '"' {
                if b[i] == '\\' {
                    i += 1;
                }
                if i < b.len() {
                    out.push(b[i]);
                }
                i += 1;
            }
            out.push(' ');
            i += 1;
        } else {
            i += 1;
        }
    }
    out
}

/// The tables written by the SQL in `text`: `INSERT [OR x] INTO t`, `REPLACE INTO t`, `DELETE FROM t`, `UPDATE t SET`.
fn written_tables(text: &str) -> BTreeSet<String> {
    let lower = text.to_lowercase();
    let words: Vec<&str> = lower.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).filter(|w| !w.is_empty()).collect();
    let mut found = BTreeSet::new();
    for (i, w) in words.iter().enumerate() {
        let at = |k: usize| words.get(i + k).copied().unwrap_or("");
        match *w {
            "insert" if at(1) == "into" => found.insert(at(2).to_string()),
            "insert" if at(1) == "or" && at(3) == "into" => found.insert(at(4).to_string()),
            "replace" if at(1) == "into" && (i == 0 || words[i - 1] != "or") => found.insert(at(2).to_string()),
            "delete" if at(1) == "from" => found.insert(at(2).to_string()),
            "update" if at(2) == "set" && at(1) != "do" => found.insert(at(1).to_string()),
            _ => false,
        };
    }
    found
}

struct Listed {
    /// table -> files listed as its writers
    writers: BTreeMap<String, BTreeSet<String>>,
    /// files listed under "Library writers not in the app"
    library_only: BTreeSet<String>,
}

fn listed() -> Listed {
    let text = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("OWNERSHIP.md")).unwrap();
    let mut writers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut library_only = BTreeSet::new();
    let mut in_library = false;
    for line in text.lines() {
        if line.starts_with("## ") {
            in_library = line.contains("not in the app");
        }
        let Some(row) = line.strip_prefix("| `") else { continue };
        let table = row.split('`').next().unwrap().to_string();
        let files: BTreeSet<String> = line.split('`').skip(1).step_by(2).filter(|s| s.ends_with(".rs")).map(str::to_string).collect();
        assert!(!files.is_empty(), "OWNERSHIP.md: the row for `{table}` names no writer");
        if in_library {
            library_only.extend(files.iter().cloned());
        }
        assert!(writers.insert(table.clone(), files).is_none(), "OWNERSHIP.md lists `{table}` twice");
    }
    Listed { writers, library_only }
}

/// table -> files that write it, found in `crates/*/src`.
fn found_writes(root: &Path) -> BTreeMap<String, BTreeSet<String>> {
    let mut files = Vec::new();
    for krate in fs::read_dir(root.join("crates")).unwrap().flatten() {
        rust_files(&krate.path().join("src"), &mut files);
    }
    let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for file in files {
        let rel = file.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
        for table in written_tables(&string_literals(&fs::read_to_string(&file).unwrap())) {
            found.entry(table).or_default().insert(rel.clone());
        }
    }
    found
}

#[test]
fn the_scanner_sees_the_statement_shapes_the_code_uses() {
    let src = r##"
        let a = "INSERT INTO one(x) VALUES(?) ON CONFLICT(x) DO UPDATE SET x=excluded.x";
        let b = "INSERT OR REPLACE INTO two(x) VALUES(?)";
        let c = format!("UPDATE three SET y=? WHERE id IN ({marks})");
        let d = r#"DELETE FROM four WHERE id=?"#;
        // DELETE FROM not_a_table: comments are not code
        let e = '"'; let f = "REPLACE INTO five(x) VALUES(1)";
        let g = "the values the UPDATE would write";
        #[cfg(test)]
        mod tests { const T: &str = "INSERT INTO fixture VALUES(1)"; }
    "##;
    let got: Vec<String> = written_tables(&string_literals(src)).into_iter().collect();
    assert_eq!(got, ["five", "four", "one", "three", "two"]);
}

#[test]
fn every_table_rust_writes_is_in_the_ownership_list_with_its_writers() {
    let root = workspace();
    let listed = listed();
    let found = found_writes(&root);
    let mut problems = Vec::new();
    for (table, files) in &found {
        let allowed = listed.writers.get(table);
        for file in files {
            if !allowed.is_some_and(|a| a.contains(file)) {
                problems.push(format!("{file} writes `{table}`, which OWNERSHIP.md does not list for it"));
            }
        }
    }
    for (table, files) in &listed.writers {
        for file in files {
            if !found.get(table).is_some_and(|f| f.contains(file)) {
                problems.push(format!("OWNERSHIP.md lists {file} as a writer of `{table}`, but it does not write it"));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn the_app_calls_only_read_functions_of_the_libraries_not_in_charge_of_their_tables() {
    let root = workspace();
    let listed = listed();
    // crates/ax-db/src/jobs.rs -> ax_db::jobs
    let modules: Vec<String> = listed
        .library_only
        .iter()
        .map(|f| {
            let parts: Vec<&str> = f.split('/').collect();
            format!("{}::{}", parts[1].replace('-', "_"), parts[3].trim_end_matches(".rs"))
        })
        .collect();
    let mut files = Vec::new();
    rust_files(&root.join("crates/ax-server/src"), &mut files);
    let mut problems = Vec::new();
    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        for module in &modules {
            for (at, _) in text.match_indices(&format!("{module}::")) {
                let name: String = text[at + module.len() + 2..].chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
                let path = format!("{module}::{name}");
                if !READ_ONLY.contains(&path.as_str()) {
                    problems.push(format!("{} calls {path}, a writer of a table Python still owns", file.display()));
                }
            }
            if text.contains(&format!("use {module}")) {
                problems.push(format!("{} imports {module}; call its read functions by full path so this test can see them", file.display()));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

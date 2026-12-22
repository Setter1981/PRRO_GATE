//! The README's table of commands and the driver's table of names are the same list.

use std::collections::BTreeSet;

use maria304_driver::session::opcodes::TABLE;

/// The names between backquotes in the first column of the table under "## Every command".
fn names_in_the_readme(readme: &str) -> Vec<String> {
    let section = readme
        .split_once("\n## Every command\n")
        .expect("the section is there")
        .1;
    let section = section.split("\n## ").next().unwrap_or_default();
    section
        .lines()
        .filter_map(|line| line.strip_prefix("| `"))
        .flat_map(|row| {
            let first = row.split(" | ").next().unwrap_or_default();
            format!("`{first}")
                .split('`')
                .skip(1)
                .step_by(2)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

#[test]
fn every_command_of_the_driver_stands_in_the_readme_once() {
    // A Windows checkout may hold the file with CRLF line ends.
    let readme = include_str!("../README.md").replace("\r\n", "\n");
    let listed = names_in_the_readme(&readme);
    let in_readme: BTreeSet<&str> = listed.iter().map(String::as_str).collect();
    assert_eq!(listed.len(), in_readme.len(), "a name stands twice");
    let in_driver: BTreeSet<&str> = TABLE
        .iter()
        .flat_map(|group| group.names)
        .copied()
        .collect();
    let missing: Vec<_> = in_driver.difference(&in_readme).collect();
    let unknown: Vec<_> = in_readme.difference(&in_driver).collect();
    assert!(missing.is_empty(), "not in the README: {missing:?}");
    assert!(unknown.is_empty(), "not in the driver: {unknown:?}");
}

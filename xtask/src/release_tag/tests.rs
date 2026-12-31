//! Tests for the check of a release tag against the versions of the commit.

use super::*;

/// The two install scripts, each with its own `release_version`.
fn build_install_scripts(
    shell_version: &str,
    powershell_version: &str,
) -> Vec<(&'static str, String)> {
    vec![
        (
            "install.sh",
            format!(
                "# release_version is set below\nrelease_version=\"{shell_version}\"\n\
                 release_version_number=\"${{release_version#v}}\"\n"
            ),
        ),
        (
            "install.ps1",
            format!("    $release_version = \"{powershell_version}\"\n"),
        ),
    ]
}

#[test]
fn a_tag_passes_only_with_the_version_of_every_file() {
    for (release_tag, workspace_version, shell_version, powershell_version, expected_problems) in [
        ("v0.8.0", "0.8.0", "v0.8.0", "v0.8.0", vec![]),
        (
            "v0.8.0",
            "0.7.0",
            "v0.7.0",
            "v0.7.0",
            vec![
                "Cargo.toml says 0.7.0, and the tag says v0.8.0",
                "install.sh installs v0.7.0, and the tag says v0.8.0",
                "install.ps1 installs v0.7.0, and the tag says v0.8.0",
            ],
        ),
        (
            "v0.8.0",
            "0.8.0",
            "v0.8.0",
            "v0.7.0",
            vec!["install.ps1 installs v0.7.0, and the tag says v0.8.0"],
        ),
        ("v0.8.0-pr.1", "0.8.0-pr.1", "v0.7.0", "v0.7.0", vec![]),
        (
            "v0.8.0-pr.1",
            "0.8.0",
            "v0.7.0",
            "v0.7.0",
            vec!["Cargo.toml says 0.8.0, and the tag says v0.8.0-pr.1"],
        ),
        (
            "v0.8.0",
            "0.8.0-pr.1",
            "v0.8.0",
            "v0.8.0",
            vec!["Cargo.toml says 0.8.0-pr.1, and the tag says v0.8.0"],
        ),
    ] {
        assert_eq!(
            list_release_tag_problems(
                release_tag,
                workspace_version,
                &build_install_scripts(shell_version, powershell_version),
            ),
            expected_problems,
            "{release_tag} on {workspace_version}"
        );
    }
}

#[test]
fn a_script_that_sets_no_release_version_is_a_problem() {
    assert_eq!(
        list_release_tag_problems(
            "v0.8.0",
            "0.8.0",
            &[(
                "install.sh",
                "release_version_number=\"0.8.0\"\n".to_string()
            )],
        ),
        vec!["install.sh sets no release_version"]
    );
}

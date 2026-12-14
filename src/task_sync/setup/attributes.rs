//! Current-path preflight. Materialization must recheck every actual task path.

use super::repository::{git, ordinary_ancestors, read_optional};
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path};

pub(super) fn check(root: &Path, admin: &Path, _marker_name: &str) -> Result<()> {
    // A deeper file would override the proposed managed root block. Refuse
    // occupancy, including ignored files, before Git reads it or runs status.
    let nested = root.join(".engram/.gitattributes");
    ordinary_ancestors(&nested)?;
    ensure!(
        fs::symlink_metadata(&nested).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
        "nested attribute file is occupied: .engram/.gitattributes"
    );
    // Inspect ordinary bounded files before Git's attribute reader accesses them.
    // In particular, status must not recurse into a directory named .gitignore
    // and apply an unchecked filter to one of its children.
    read_optional(&root.join(".gitignore"))?;
    read_optional(&root.join(".gitattributes"))?;
    let info = admin.join("info/attributes");
    ordinary_ancestors(&info)?;
    match fs::symlink_metadata(&info) {
        Ok(_) => {
            read_optional(&info)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let paths = [
        ".engram/project.json",
        ".engram/tasks/00000000-0000-7000-8000-000000000001.json",
        ".engram/.gitignore",
        ".engram/.gitattributes",
    ];
    let mut args = vec![
        "check-attr",
        "-z",
        "filter",
        "diff",
        "merge",
        "working-tree-encoding",
        "eol",
        "ident",
        "--",
    ];
    args.extend(paths);
    let output = git(root, &args)?;
    let fields: Vec<_> = output.split(|byte| *byte == 0).collect();
    ensure!(
        fields.last() == Some(&&b""[..]) && (fields.len() - 1) % 3 == 0,
        "malformed Git attribute result"
    );
    ensure!(
        fields.len() - 1 == paths.len() * 6 * 3,
        "incomplete Git attribute result"
    );
    for record in fields[..fields.len() - 1].as_chunks::<3>().0 {
        let path = std::str::from_utf8(record[0])?;
        let attribute = std::str::from_utf8(record[1])?;
        let value = std::str::from_utf8(record[2])?;
        let safe = matches!(value, "unset" | "unspecified")
            || matches!(
                (attribute, value),
                ("eol", "lf") | ("diff" | "merge", "set")
            );
        let expected = match attribute {
            "eol" => r#""lf", "unset" or "unspecified""#,
            "diff" | "merge" => r#""set", "unset" or "unspecified""#,
            _ => r#""unset" or "unspecified""#,
        };
        ensure!(
            safe,
            "Git attribute policy refused for {path}: {attribute}={value:?}; expected {expected}; resolve conflicting Git attribute overrides, then retry task-sync setup-prepare or task-sync setup-materialize with the original selection; no task publication approved"
        );
    }
    Ok(())
}

pub(super) fn materialized(
    basis: &super::Basis,
    documents: &std::collections::BTreeMap<String, Vec<u8>>,
) -> Result<()> {
    let root = &basis.repository;
    for relative in [".engram/tasks/.gitattributes", ".engram/tasks/.gitignore"] {
        let path = root.join(relative);
        ordinary_ancestors(&path)?;
        ensure!(
            fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
            "nested shared policy is occupied; preserve it and resolve before publication"
        );
    }
    // Safely inspect the complete ordinary files before Git reads them. Report
    // effective policy refusals before checking exact recorded after bytes, so
    // an appended ignore rule retains its actionable policy/remedy diagnostic.
    let directory = super::files::Directory::open(root)?.child(Path::new(".engram"))?;
    for edit in &basis.edits {
        directory.read(Path::new(&edit.path))
            .with_context(|| format!("published setup {} cannot be fully inspected within the safety bound; preserve state and restore recorded after bytes", edit.path))?
            .with_context(|| format!("published setup {} is missing; preserve state and restore recorded after bytes", edit.path))?;
    }
    let info = super::repository::git_path(root, "--git-common-dir")?.join("info/attributes");
    ordinary_ancestors(&info)?;
    if info.exists() {
        read_optional(&info)?;
    }
    verify_paths(root, &basis.git_directory, documents, None)?;
    // Managed blocks can exceed the before-file cap. A policy-safe edit must
    // still match the complete recorded output before any shared publication.
    for edit in &basis.edits {
        ensure!(
            directory.read_bounded(Path::new(&edit.path), edit.after.len())
                .with_context(|| format!("published setup {} differs from recorded after bytes; preserve state and restore them before retrying", edit.path))?
                .as_ref() == Some(&edit.after),
            "published setup {} differs from recorded after bytes; preserve state and restore them before retrying", edit.path
        );
    }
    Ok(())
}

/// Evaluate the exact managed attribute rules from their retained file before a
/// fresh metadata directory is published. Git's info attributes still override
/// them, just as they will override the final nested policy; nothing is written.
pub(super) fn staged(
    basis: &super::Basis,
    documents: &std::collections::BTreeMap<String, Vec<u8>>,
    retained_attributes: &Path,
) -> Result<()> {
    let root = &basis.repository;
    let info = super::repository::git_path(root, "--git-common-dir")?.join("info/attributes");
    ordinary_ancestors(&info)?;
    if info.exists() {
        read_optional(&info)?;
    }
    ordinary_ancestors(retained_attributes).with_context(|| {
        format!(
            "staged task attribute policy file cannot be read at {}: linked or reparse ancestor refused; preserve state and retry task-sync setup-materialize; no task publication approved",
            retained_attributes.display()
        )
    })?;
    let staged_bytes = read_optional(retained_attributes)
        .with_context(|| {
            format!(
                "staged task attribute policy file cannot be read at {}; verify file permissions and retained setup state, then retry task-sync setup-materialize; no task publication approved",
                retained_attributes.display()
            )
        })?
        .with_context(|| {
            format!(
                "staged task attribute policy file is missing at {}; preserve state and retry task-sync setup-materialize; no task publication approved",
                retained_attributes.display()
            )
        })?;
    ensure!(
        !staged_bytes.is_empty(),
        "staged task attribute policy file is empty at {}; preserve state and retry task-sync setup-materialize; no task publication approved",
        retained_attributes.display()
    );
    ensure!(
        super::repository::git_allow_missing(
            root,
            &["check-ignore", "--no-index", "--", ".engram"]
        )?
        .is_empty(),
        "shared task path is ignored; resolve policy before publication"
    );
    verify_paths(
        root,
        &basis.git_directory,
        documents,
        Some(retained_attributes),
    )
}

const MANAGED_ATTRIBUTES: [(&str, &str); 7] = [
    ("text", "set"),
    ("eol", "lf"),
    ("filter", "unset"),
    ("diff", "set"),
    ("merge", "set"),
    ("working-tree-encoding", "unset"),
    ("ident", "unset"),
];

const STAGED_POLICY_PROBE_PATH: &str = ".engram/.engram-staged-attributes-probe";

fn format_staged_attributes_arg(path: &Path) -> Result<String> {
    let absolute = std::path::absolute(path)
        .context("retained task attribute policy has no supported Git path spelling")?;
    let path = crate::task_sync::git::plain_path(&absolute)
        .context("retained task attribute policy has no supported Git path spelling")?;
    let path = path
        .to_str()
        .context("retained task attribute policy path is not Unicode")?;
    ensure!(
        !path.is_empty() && !path.starts_with('~') && !path.contains(['\0', '\r', '\n']),
        "retained task attribute policy has no supported Git path spelling"
    );
    Ok(format!("core.attributesFile={path}"))
}

fn verify_paths(
    root: &Path,
    scratch_root: &Path,
    documents: &std::collections::BTreeMap<String, Vec<u8>>,
    staged_policy: Option<&Path>,
) -> Result<()> {
    let override_arg = staged_policy
        .map(format_staged_attributes_arg)
        .transpose()?;
    verify_paths_with_override_arg(root, scratch_root, documents, override_arg.as_deref())
}

fn verify_paths_with_override_arg(
    root: &Path,
    scratch_root: &Path,
    documents: &std::collections::BTreeMap<String, Vec<u8>>,
    override_arg: Option<&str>,
) -> Result<()> {
    // Always verify in an isolated repository that Git can read the staged
    // attributes file; otherwise higher-precedence info/attributes rules that
    // supply all seven managed values would mask an unreadable file.
    let probe_error = if let Some(staged_arg) = override_arg {
        match git_can_read_staged_attributes(scratch_root, staged_arg) {
            Ok(true) => None,
            Ok(false) => {
                return Err(anyhow::anyhow!(
                    "staged task attribute policy file could not be read by Git ({staged_arg}): Git did not apply managed attributes from the staged policy file; verify the attributes file exists, is readable, and has a Git-supported path, then retry task-sync setup-materialize; no task publication approved"
                ));
            }
            Err(error) => Some((staged_arg, error)),
        }
    } else {
        None
    };
    let paths: Vec<_> = documents
        .keys()
        .map(|path| format!(".engram/{path}"))
        .collect();
    for paths in paths.chunks(128) {
        let mut args = Vec::new();
        if let Some(value) = override_arg {
            args.extend(["-c", value]);
        }
        args.extend([
            "check-attr",
            "-z",
            "text",
            "eol",
            "filter",
            "diff",
            "merge",
            "working-tree-encoding",
            "ident",
            "--",
        ]);
        args.extend(paths.iter().map(String::as_str));
        let output = git(root, &args)?;
        let fields: Vec<_> = output.split(|byte| *byte == 0).collect();
        ensure!(
            fields.last() == Some(&&b""[..])
                && fields.len() - 1 == paths.len() * MANAGED_ATTRIBUTES.len() * 3,
            "incomplete materialized Git attribute result"
        );
        for (path_index, records) in fields[..fields.len() - 1]
            .as_chunks::<3>()
            .0
            .as_chunks::<{ MANAGED_ATTRIBUTES.len() }>()
            .0
            .iter()
            .enumerate()
        {
            let mut entries = [("", "", ""); MANAGED_ATTRIBUTES.len()];
            for (attr_index, record) in records.iter().enumerate() {
                let path = std::str::from_utf8(record[0])?;
                let attribute = std::str::from_utf8(record[1])?;
                let value = std::str::from_utf8(record[2])?;
                let (expected_attribute, expected_value) = MANAGED_ATTRIBUTES[attr_index];
                ensure!(
                    path == paths[path_index] && attribute == expected_attribute,
                    "misrouted materialized Git attribute result"
                );
                entries[attr_index] = (attribute, value, expected_value);
            }
            if let Some((attribute, value, expected_value)) = entries
                .iter()
                .copied()
                .find(|(_, value, expected_value)| value != expected_value)
            {
                let path = &paths[path_index];
                if let Some((staged_arg, probe_error)) = probe_error {
                    return Err(probe_error.context(format!(
                        "effective task attribute policy refused for {path}: {attribute}={value:?}; expected {expected_value:?}; staged policy readability probe also failed ({staged_arg}); resolve conflicting Git attribute overrides or verify the staged policy file, then retry task-sync setup-materialize; no task publication approved"
                    )));
                }
                return Err(anyhow::anyhow!(
                    "effective task attribute policy refused for {path}: {attribute}={value:?}; expected {expected_value:?}; resolve conflicting Git attribute overrides, then retry task-sync setup-materialize; no task publication approved"
                ));
            }
        }
        if override_arg.is_none() {
            let input: Vec<_> = paths
                .iter()
                .flat_map(|path| path.as_bytes().iter().copied().chain(std::iter::once(0)))
                .collect();
            ensure!(
                super::repository::git_input_allow_missing(
                    root,
                    &["check-ignore", "--no-index", "-z", "--stdin"],
                    &input
                )?
                .is_empty(),
                "shared task path is ignored; resolve policy before publication"
            );
        }
    }
    if let Some((staged_arg, probe_error)) = probe_error {
        return Err(probe_error.context(format!(
            "staged task attribute policy file readability probe failed ({staged_arg}); verify the attributes file exists, is readable, and has a Git-supported path, then retry task-sync setup-materialize; no task publication approved"
        )));
    }
    Ok(())
}

/// Probe `staged_arg` in a minimal isolated Git repository under `scratch_root`
/// with system and global Git config/attributes disabled so higher-precedence
/// repository or host rules cannot mask an unreadable `core.attributesFile`.
fn git_can_read_staged_attributes(scratch_root: &Path, staged_arg: &str) -> Result<bool> {
    let probe_dir = tempfile::Builder::new()
        .prefix("engram-attr-probe-")
        .tempdir_in(scratch_root)
        .with_context(|| {
            format!(
                "create isolated Git attribute probe directory in {}",
                scratch_root.display()
            )
        })?;
    let git_dir = probe_dir.path().join(".git");
    fs::create_dir(&git_dir).context("create isolated Git attribute probe repository")?;
    fs::create_dir(git_dir.join("objects"))
        .context("create isolated Git attribute probe objects directory")?;
    fs::create_dir(git_dir.join("refs"))
        .context("create isolated Git attribute probe refs directory")?;
    fs::write(git_dir.join("HEAD"), b"ref: refs/heads/main\n")
        .context("write isolated Git attribute probe HEAD")?;
    fs::write(
        git_dir.join("config"),
        b"[core]\n\trepositoryformatversion = 0\n\tbare = false\n",
    )
    .context("write isolated Git attribute probe config")?;
    let absent_global_config = probe_dir.path().join("absent-global-config");
    let absent_global_config =
        crate::task_sync::git::plain_path(&absent_global_config).unwrap_or(absent_global_config);
    let mut command = crate::task_sync::git::command(
        probe_dir.path(),
        &[
            "-c",
            staged_arg,
            "check-attr",
            "-z",
            "text",
            "eol",
            "filter",
            "diff",
            "merge",
            "working-tree-encoding",
            "ident",
            "--",
            STAGED_POLICY_PROBE_PATH,
        ],
    );
    command
        .env_remove("GIT_ATTR_SOURCE")
        .env_remove("GIT_CONFIG_SYSTEM")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", &absent_global_config)
        .env("GIT_ATTR_NOSYSTEM", "1");
    let output = crate::task_sync::git::run_query_command(
        command,
        "check-attr",
        false,
        None,
        crate::operation_time::MINIMUM,
        crate::task_sync::git::QueryStderrPolicy::ErrorOnly,
    )?;
    let fields: Vec<_> = output.split(|byte| *byte == 0).collect();
    if fields.last() != Some(&&b""[..]) || fields.len() - 1 != MANAGED_ATTRIBUTES.len() * 3 {
        return Ok(false);
    }
    Ok(fields[..fields.len() - 1]
        .as_chunks::<3>()
        .0
        .iter()
        .zip(MANAGED_ATTRIBUTES)
        .all(|(record, (expected_attribute, expected_value))| {
            record[0] == STAGED_POLICY_PROBE_PATH.as_bytes()
                && record[1] == expected_attribute.as_bytes()
                && record[2] == expected_value.as_bytes()
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn test_basis(root: &Path, git_directory: &Path) -> super::super::Basis {
        super::super::Basis {
            repository: root.to_path_buf(),
            git_directory: git_directory.to_path_buf(),
            project_file: root.join(".engram-project"),
            project_id: crate::ProjectId("attributes-fixture".into()),
            marker: b"attributes-fixture\n".to_vec(),
            branch: "ordinary".into(),
            head: None,
            assertions: super::super::Assertions {
                visibility: "private".into(),
                readership: "maintainers".into(),
                profile: crate::task_sync::FORMAT.into(),
                include_notes: false,
                origin_machine: None,
            },
            edits: Vec::new(),
        }
    }

    fn init_repo() -> (
        crate::test_support::TempHome,
        std::path::PathBuf,
        std::path::PathBuf,
        BTreeMap<String, Vec<u8>>,
    ) {
        let owned = crate::test_support::temp_home().unwrap();
        let repo = owned.path().join("repo");
        fs::create_dir(&repo).unwrap();
        git(
            &repo,
            &["init", "-q", "--template=", "--initial-branch=main"],
        )
        .unwrap();
        let repo = fs::canonicalize(&repo).unwrap();
        let git_dir = super::super::repository::git_path(&repo, "--git-dir").unwrap();
        fs::create_dir_all(git_dir.join("info")).unwrap();
        let mut documents = BTreeMap::new();
        documents.insert("project.json".into(), b"{}\n".to_vec());
        documents.insert(
            "tasks/00000000-0000-7000-8000-000000000001.json".into(),
            b"{}\n".to_vec(),
        );
        (owned, repo, git_dir, documents)
    }

    #[test]
    fn staged_attributes_accepts_canonical_long_path_and_diagnoses_unsafe_overrides() {
        let (_owned, repo, git_dir, documents) = init_repo();
        let basis = test_basis(&repo, &git_dir);
        let deep = git_dir
            .join("a".repeat(90))
            .join("b".repeat(90))
            .join("c".repeat(90));
        fs::create_dir_all(&deep).unwrap();
        let retained = deep.join(".gitattributes");
        let policy = super::super::policy::propose(".gitattributes", None).unwrap();
        fs::write(&retained, &policy.after).unwrap();
        let canonical = fs::canonicalize(&retained).unwrap();

        staged(&basis, &documents, &canonical).unwrap();

        let info = git_dir.join("info/attributes");
        fs::write(&info, b".engram/project.json !text\n").unwrap();
        let err = staged(&basis, &documents, &canonical)
            .unwrap_err()
            .to_string();
        assert!(err.contains(".engram/project.json"), "{err}");
        assert!(err.contains(r#"text="unspecified""#), "{err}");
        assert!(err.contains(r#"expected "set""#), "{err}");
        assert!(
            err.contains("resolve conflicting Git attribute overrides"),
            "{err}"
        );
        assert!(!err.contains("could not be read by Git"), "{err}");

        fs::write(&info, b".engram/project.json filter=unsafe-driver\n").unwrap();
        let err = staged(&basis, &documents, &canonical)
            .unwrap_err()
            .to_string();
        assert!(err.contains(r#"filter="unsafe-driver""#), "{err}");
        assert!(err.contains(r#"expected "unset""#), "{err}");

        fs::write(
            &info,
            b"* !text !eol !filter !diff !merge !working-tree-encoding !ident\n",
        )
        .unwrap();
        let err = staged(&basis, &documents, &canonical)
            .unwrap_err()
            .to_string();
        assert!(err.contains(r#"text="unspecified""#), "{err}");
        assert!(
            err.contains("resolve conflicting Git attribute overrides"),
            "{err}"
        );
        assert!(!err.contains("could not be read by Git"), "{err}");

        fs::write(
            &info,
            b"* -text eol=lf -filter diff merge -working-tree-encoding -ident\n",
        )
        .unwrap();
        let err = staged(&basis, &documents, &canonical)
            .unwrap_err()
            .to_string();
        assert!(err.contains(r#"text="unset""#), "{err}");
        assert!(
            err.contains("resolve conflicting Git attribute overrides"),
            "{err}"
        );
        assert!(!err.contains("could not be read by Git"), "{err}");
    }

    #[test]
    fn staged_attributes_refuses_missing_directory_and_git_unreadable_file_with_named_reason() {
        let (_owned, repo, git_dir, documents) = init_repo();
        let basis = test_basis(&repo, &git_dir);

        let missing = git_dir.join("missing.gitattributes");
        let err = staged(&basis, &documents, &missing)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("staged task attribute policy file is missing"),
            "{err}"
        );
        assert!(!err.contains("text="), "{err}");

        let dir_path = git_dir.join("dir.gitattributes");
        fs::create_dir(&dir_path).unwrap();
        let err = staged(&basis, &documents, &dir_path)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("staged task attribute policy file cannot be read"),
            "{err}"
        );
        assert!(!err.contains("text="), "{err}");

        // Exercise the Git-level unreadability check directly (on Windows, a raw
        // \\?\ verbatim path to a real existing file reproduces Git silently
        // failing to open core.attributesFile).
        let retained = git_dir.join("retained.gitattributes");
        let policy = super::super::policy::propose(".gitattributes", None).unwrap();
        fs::write(&retained, &policy.after).unwrap();
        #[cfg(windows)]
        let unreadable_arg = format!(
            "core.attributesFile={}",
            fs::canonicalize(&retained).unwrap().display()
        );
        #[cfg(not(windows))]
        let unreadable_arg = format!("core.attributesFile={}", missing.display());

        let err =
            verify_paths_with_override_arg(&repo, &git_dir, &documents, Some(&unreadable_arg))
                .unwrap_err()
                .to_string();
        assert!(
            err.contains("staged task attribute policy file could not be read by Git"),
            "{err}"
        );
        assert!(!err.contains("text="), "{err}");

        for info_rule in [
            b"* eol=crlf\n".as_slice(),
            b"*.txt !text !eol !filter !diff !merge !working-tree-encoding !ident\n".as_slice(),
            b"* -text eol=lf -filter diff merge -working-tree-encoding -ident\n".as_slice(),
            b"* text eol=lf -filter diff merge -working-tree-encoding -ident\n".as_slice(),
        ] {
            fs::write(git_dir.join("info/attributes"), info_rule).unwrap();
            let err =
                verify_paths_with_override_arg(&repo, &git_dir, &documents, Some(&unreadable_arg))
                    .unwrap_err()
                    .to_string();
            assert!(
                err.contains("staged task attribute policy file could not be read by Git"),
                "{err}"
            );
            assert!(!err.contains("text="), "{err}");
        }

        // If the diagnostic probe scratch root is unavailable while the repo
        // matches all seven attributes via info/attributes, refuse rather than
        // approving an unverified staged attributes file.
        let readable_arg = format_staged_attributes_arg(&retained).unwrap();
        let err = verify_paths_with_override_arg(
            &repo,
            &git_dir.join("missing-probe-root"),
            &documents,
            Some(&readable_arg),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("staged task attribute policy file readability probe failed"),
            "{err}"
        );

        // If the diagnostic probe scratch root is unavailable alongside a real
        // attribute mismatch, retain the known mismatch diagnostic alongside
        // the probe error context.
        fs::write(
            git_dir.join("info/attributes"),
            b".engram/project.json !text\n",
        )
        .unwrap();
        let err = verify_paths_with_override_arg(
            &repo,
            &git_dir.join("missing-probe-root"),
            &documents,
            Some(&readable_arg),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains(".engram/project.json"), "{err}");
        assert!(err.contains(r#"text="unspecified""#), "{err}");
        assert!(err.contains(r#"expected "set""#), "{err}");
        assert!(
            err.contains("staged policy readability probe also failed"),
            "{err}"
        );

        let leftover_probes: Vec<_> = fs::read_dir(&git_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("engram-attr-probe-")
            })
            .collect();
        assert!(leftover_probes.is_empty(), "{leftover_probes:?}");
    }
}

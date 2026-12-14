//! Explicit local provisioning. A failed Git operation is preserved for inspection;
//! no registration, branch or worktree is forcibly removed or reset on retry.

use super::{DIRECTORY_NAME, DataWorktree, PrivateDirectory, QUERY_BOUND, git_path, query};
use anyhow::{Context, Result, ensure};
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use std::{
    collections::BTreeSet,
    fs,
    io::{Read, Write},
    path::Path,
};

const LOCK_REASON: &str = "Persistent Engram task and evidence data; retire explicitly";
const MANAGED_ATTRIBUTE_RULE: &str =
    ".engram/** text eol=lf -filter diff merge -working-tree-encoding -ident";
const MANAGED_ATTRIBUTE_RULE_LINE: &[u8] =
    b".engram/** text eol=lf -filter diff merge -working-tree-encoding -ident\n";
const CRLF_RESTORE_LIST_NAME: &str = "engram-crlf-restore-paths.nul";
const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const EMPTY_TREE_SHA256: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";
const ATTRIBUTE_PROBES: [&str; 3] = [
    ".engram/project.json",
    ".engram/tasks/00000000-0000-7000-8000-000000000001.json",
    ".engram/memories/probe/head.json",
];
const MANAGED_ATTRIBUTES: [(&str, &[u8]); 7] = [
    ("text", b"set"),
    ("eol", b"lf"),
    ("filter", b"unset"),
    ("diff", b"set"),
    ("merge", b"set"),
    ("working-tree-encoding", b"unset"),
    ("ident", b"unset"),
];

#[derive(Debug, serde::Serialize)]
pub struct Initialization {
    pub checkout: std::path::PathBuf,
    pub reference: String,
    pub created: bool,
    pub locked: bool,
}

/// Create the fixed, ignored orphan checkout, or lock the same admitted checkout,
/// and install the data-worktree-scoped managed `.engram/**` Git attribute
/// policy (`text eol=lf -filter diff merge -working-tree-encoding -ident`) via
/// `<data_admin>/info/attributes` and `<data_admin>/config.worktree`
/// (`core.attributesFile` plus `attr.tree = <empty tree>` on Git >= 2.43 so
/// incoming tracked `.gitattributes` cannot override the data worktree's policy
/// while remaining compatible with `setup-prepare` and `setup-materialize`,
/// enabling `extensions.worktreeConfig = true` and
/// `core.repositoryformatversion = 1` on `<common>/config` only after verifying
/// Git >= 2.43 and no conflicting `core.worktree`, `core.bare=true`, unknown
/// `extensions.*`, inactive `config.worktree` files, or `<common>/info/attributes`
/// rules exist). On an existing committed checkout, detects tracked `.engram/**`
/// CRLF files without mutating working-tree files or staging index entries, and
/// records any multi-file verified restore path list strictly inside
/// `<data_admin>/engram-crlf-restore-paths.nul`. No commit, network operation,
/// SQLite access, or code-checkout file/attribute edit is performed.
///
/// # Errors
/// Refuses another project, unsafe paths, an occupied destination, an existing
/// branch without its admitted checkout, conflicting repository config or
/// `info/attributes` rules, existing CRLF `.engram/**` files needing restore,
/// or contention. Partial Git state stays.
pub fn initialize(
    marker: &Path,
    project: &crate::ProjectId,
    branch: &str,
) -> Result<Initialization> {
    let code = super::project::code_for_project(marker, project)?;
    ensure!(
        git_path(&code, "--show-toplevel")? == code,
        "select the exact main code checkout"
    );
    let common = git_path(&code, "--git-common-dir")?;
    ensure!(
        git_path(&code, "--git-dir")? == common,
        "select the main code checkout, not a linked code worktree"
    );
    ensure!(
        !branch.is_empty() && !branch.starts_with('-'),
        "select an ordinary data branch name"
    );
    let reference = format!("refs/heads/{branch}");
    query(&code, &["check-ref-format", &reference], false)?;
    super::check_code_path_untracked(&code)?;
    let admin = PrivateDirectory::open(&common)?;
    let lock_name = Path::new("engram-data.lock");
    let file = match admin.open_file(lock_name, true, true) {
        Ok(file) => file,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists) =>
        {
            admin.open_file(lock_name, true, false)?
        }
        Err(error) => return Err(error),
    };
    let _lock = crate::task_sync::file_lock::HeldLock::try_acquire(file)
        .map_err(|error| anyhow::anyhow!("data-worktree initialization busy: {error}"))?;
    require_attr_tree_git_version(&code)?;
    check_worktree_config_compatible(&code, &admin)?;
    check_common_info_attributes_conflicts(&admin)?;
    let checkout = code.join(DIRECTORY_NAME);
    let checkout_argument = crate::task_sync::git::plain_path(&checkout)
        .context("data-worktree path has no supported Git spelling")?;
    let checkout_argument = checkout_argument
        .to_str()
        .context("data-worktree path must be UTF-8")?;
    let created = match fs::symlink_metadata(&checkout) {
        Ok(_) => {
            // Never add an ignore rule to hide an unadmitted occupant.
            DataWorktree::observe(&code, &checkout, branch)?;
            false
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ensure!(
                query(
                    &code,
                    &["rev-parse", "--verify", "--quiet", &reference],
                    true
                )?
                .is_empty(),
                "existing data branch requires its admitted worktree; no branch is reset or replaced"
            );
            ensure_ignored(&code, &admin)?;
            query(&code, &["worktree", "add", "--orphan", "-b", branch, "--lock", "--reason", LOCK_REASON,
                checkout_argument], false)
                .context("data-worktree creation refused; preserve any partial registration and checkout before retrying")?;
            true
        }
        Err(error) => return Err(error.into()),
    };
    let selected = DataWorktree::observe(&code, &checkout, branch)?;
    let data_admin = PrivateDirectory::open(&selected.git_directory)?;
    if data_admin
        .read_bounded(Path::new("locked"), 4096)?
        .is_none()
    {
        query(
            &code,
            &[
                "worktree",
                "lock",
                "--reason",
                LOCK_REASON,
                checkout_argument,
            ],
            false,
        )?;
    }
    ensure!(
        data_admin
            .read_bounded(Path::new("locked"), 4096)?
            .is_some(),
        "data worktree lock was not retained"
    );
    ensure_lf_attributes(&code, &admin, &selected, &data_admin)?;
    Ok(Initialization {
        checkout,
        reference,
        created,
        locked: true,
    })
}

fn ensure_ignored(code: &Path, admin: &PrivateDirectory) -> Result<()> {
    // The directory does not exist yet. Preserve the trailing slash so Git
    // evaluates directory-only ignore rules against the prospective directory.
    let directory = format!("{DIRECTORY_NAME}/");
    let ignored = || {
        query(
            code,
            &["check-ignore", "--no-index", "--", &directory],
            true,
        )
    };
    if !ignored()?.is_empty() {
        return Ok(());
    }
    append_info_rule(admin, "exclude", b"/.engram-data/\n", "local exclude", None)?;
    ensure!(
        !ignored()?.is_empty(),
        "local data-worktree exclusion did not take effect"
    );
    Ok(())
}

fn ensure_lf_attributes(
    code: &Path,
    admin: &PrivateDirectory,
    selected: &DataWorktree,
    data_admin: &PrivateDirectory,
) -> Result<()> {
    // Keep the managed attribute policy strictly scoped to the data worktree via
    // Git worktree-local config so code-checkout attributes stay untouched even
    // for tracked files under `.engram/`. Pin `attr.tree` to the empty tree in
    // the data worktree's config (verified Git >= 2.43) so incoming tracked
    // `.gitattributes` files cannot override `<data_admin>/info/attributes`
    // during fast-forward checkouts while preserving full compatibility with
    // `task-sync setup-prepare` and `task-sync setup-materialize`.
    ensure_worktree_config_enabled(code, admin)?;
    append_info_rule(
        data_admin,
        "attributes",
        MANAGED_ATTRIBUTE_RULE_LINE,
        "data-worktree attributes",
        Some(MANAGED_ATTRIBUTE_RULE.as_bytes()),
    )?;
    let attributes_path = selected.git_directory.join("info").join("attributes");
    let attributes_value = format_attributes_file_path(&attributes_path)?;
    ensure_worktree_config_value(&selected.checkout, "core.attributesFile", &attributes_value)?;
    let empty_tree = empty_tree_oid(&selected.checkout)?;
    ensure_worktree_config_value(&selected.checkout, "attr.tree", empty_tree)?;
    let tracked = match selected.head.as_deref() {
        Some(head) => Some(tracked_engram_blobs(&selected.checkout, head)?),
        None => None,
    };
    verify_lf_attributes_effective(
        &selected.checkout,
        tracked.as_ref().map_or(&[][..], |t| &t.blobs),
    )?;
    if let Some(tracked) = tracked.as_ref() {
        check_no_existing_crlf_engram_files(
            &selected.checkout,
            &selected.git_directory,
            data_admin,
            tracked,
        )?;
    } else {
        remove_crlf_restore_list(data_admin)?;
    }
    Ok(())
}

fn require_attr_tree_git_version(code: &Path) -> Result<()> {
    let raw = query(code, &["--version"], false)?;
    parse_git_version_at_least(&raw, (2, 43))
}

fn parse_git_version_at_least(raw: &[u8], minimum: (u32, u32)) -> Result<()> {
    let text = std::str::from_utf8(raw).context("git --version output is not valid UTF-8")?;
    let trimmed = text.trim();
    let version = trimmed
        .strip_prefix("git version ")
        .with_context(|| format!("unrecognized git --version output: {trimmed:?}"))?;
    let mut parts = version.split('.');
    let major = parts
        .next()
        .and_then(|part| part.parse::<u32>().ok())
        .with_context(|| format!("unrecognized Git major version in {trimmed:?}"))?;
    let minor = parts
        .next()
        .and_then(|part| {
            let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<u32>().ok()
        })
        .with_context(|| format!("unrecognized Git minor version in {trimmed:?}"))?;
    ensure!(
        (major, minor) >= minimum,
        "task-sync data-init requires Git {}.{} or newer so worktree-scoped attr.tree protects .engram/** from incoming .gitattributes overrides (found Git {major}.{minor}); upgrade Git before retrying task-sync data-init",
        minimum.0,
        minimum.1
    );
    Ok(())
}

struct WorktreeConfigState {
    needs_version_upgrade: bool,
    needs_extension_enable: bool,
}

fn check_worktree_config_compatible(
    code: &Path,
    admin: &PrivateDirectory,
) -> Result<WorktreeConfigState> {
    // Git reads repositoryFormatVersion and extensions.* directly from the
    // repository config without following include.path directives.
    let direct_raw = query(
        code,
        &["config", "--local", "--no-includes", "--list", "-z"],
        true,
    )?;
    let mut format_version: Option<String> = None;
    let mut extra_extensions = BTreeSet::new();
    for entry in direct_raw
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let entry =
            std::str::from_utf8(entry).context("repository local Git config entry is not UTF-8")?;
        let (key, value) = match entry.split_once('\n') {
            Some((key, value)) => (key, Some(value)),
            None => (entry, None),
        };
        if key == "core.repositoryformatversion" {
            format_version = Some(value.unwrap_or_default().trim().to_owned());
        } else if let Some(ext) = key.strip_prefix("extensions.")
            && ext != "worktreeconfig"
        {
            extra_extensions.insert(key.to_owned());
        }
    }
    let version_num = match format_version.as_deref() {
        None | Some("" | "0") => 0_u32,
        Some(text) => text
            .parse::<u32>()
            .context("core.repositoryformatversion must be an integer")?,
    };
    let enabled = query(
        code,
        &[
            "config",
            "--local",
            "--no-includes",
            "--bool",
            "--get",
            "extensions.worktreeConfig",
        ],
        true,
    )?;
    let needs_version_upgrade = version_num == 0;
    let needs_extension_enable = enabled != b"true\n";
    if !needs_version_upgrade && !needs_extension_enable {
        return Ok(WorktreeConfigState {
            needs_version_upgrade: false,
            needs_extension_enable: false,
        });
    }
    let included_raw = query(
        code,
        &["config", "--local", "--includes", "--list", "-z"],
        true,
    )?;
    let mut has_core_worktree = false;
    for entry in included_raw
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let entry =
            std::str::from_utf8(entry).context("repository local Git config entry is not UTF-8")?;
        let key = entry.split_once('\n').map_or(entry, |(key, _)| key);
        if key == "core.worktree" {
            has_core_worktree = true;
            break;
        }
    }
    ensure!(
        !has_core_worktree,
        "repository local Git config sets core.worktree; enabling extensions.worktreeConfig would apply core.worktree to linked worktrees including .engram-data; move core.worktree into <common>/config.worktree (per git-config(1)) and enable extensions.worktreeConfig before retrying task-sync data-init"
    );
    let bare = query(
        code,
        &[
            "config",
            "--local",
            "--includes",
            "--bool",
            "--get",
            "core.bare",
        ],
        true,
    )?;
    ensure!(
        bare != b"true\n",
        "repository local Git config sets core.bare=true; enabling extensions.worktreeConfig would apply core.bare to linked worktrees; move core.bare into <common>/config.worktree before retrying task-sync data-init"
    );
    if needs_version_upgrade && let Some(first_ext) = extra_extensions.first() {
        return Err(anyhow::anyhow!(
            "repository local Git config sets {first_ext} while core.repositoryformatversion is 0; upgrading to format version 1 for worktree-scoped attributes would make Git strictly validate unknown extensions; remove or migrate {first_ext} before retrying task-sync data-init"
        ));
    }
    if needs_extension_enable {
        check_no_inactive_worktree_configs(admin)?;
    }
    Ok(WorktreeConfigState {
        needs_version_upgrade,
        needs_extension_enable,
    })
}

fn check_no_inactive_worktree_configs(admin: &PrivateDirectory) -> Result<()> {
    match admin.dir().symlink_metadata(Path::new("config.worktree")) {
        Ok(_) => {
            return Err(anyhow::anyhow!(
                "existing inactive worktree config file (<common>/config.worktree) found while extensions.worktreeConfig is disabled; enabling extensions.worktreeConfig would activate those settings for the main code checkout; remove or audit <common>/config.worktree and enable extensions.worktreeConfig explicitly before retrying task-sync data-init"
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let worktrees = match admin.child(Path::new("worktrees")) {
        Ok(dir) => dir,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    for entry in worktrees.dir().entries()? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let name = entry.file_name();
        ensure!(
            !file_type.is_symlink(),
            "unexpected symlink under <common>/worktrees/{}; inspect repository worktree metadata before retrying task-sync data-init",
            name.to_string_lossy()
        );
        if !file_type.is_dir() {
            continue;
        }
        let wt = worktrees.child(Path::new(&name))?;
        match wt.dir().symlink_metadata(Path::new("config.worktree")) {
            Ok(_) => {
                return Err(anyhow::anyhow!(
                    "existing inactive worktree config file (<common>/worktrees/{}/config.worktree) found while extensions.worktreeConfig is disabled; enabling extensions.worktreeConfig would activate those settings for that linked worktree; remove or audit it and enable extensions.worktreeConfig explicitly before retrying task-sync data-init",
                    name.to_string_lossy()
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn ensure_worktree_config_enabled(code: &Path, admin: &PrivateDirectory) -> Result<()> {
    let state = check_worktree_config_compatible(code, admin)?;
    if state.needs_version_upgrade {
        query(
            code,
            &["config", "--local", "core.repositoryformatversion", "1"],
            false,
        )?;
    }
    if state.needs_extension_enable {
        query(
            code,
            &["config", "--local", "extensions.worktreeConfig", "true"],
            false,
        )?;
    }
    Ok(())
}

fn check_common_info_attributes_conflicts(admin: &PrivateDirectory) -> Result<()> {
    let info = match admin.child(Path::new("info")) {
        Ok(info) => info,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let Some(bytes) = info.read_bounded(Path::new("attributes"), 64 * 1024)? else {
        return Ok(());
    };
    let text =
        std::str::from_utf8(&bytes).context("common Git info/attributes is not valid UTF-8")?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut macros = BTreeSet::new();
    let mut conflict: Option<(usize, String)> = None;
    for (index, raw_line) in text.split('\n').enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.bytes().all(|byte| byte.is_ascii_whitespace()) || line.starts_with('#') {
            continue;
        }
        let (pattern, attrs_rest) = split_gitattribute_line(line);
        if let Some(macro_name) = pattern.strip_prefix("[attr]") {
            if !macro_name.is_empty() {
                macros.insert(macro_name.to_owned());
            }
            continue;
        }
        let unquoted = unquote_gitattribute_pattern(pattern);
        if unquoted
            .as_deref()
            .is_some_and(pattern_disjoint_from_engram)
        {
            continue;
        }
        let tokens: Vec<&str> = attrs_rest.split_ascii_whitespace().collect();
        let has_conflict = tokens
            .iter()
            .any(|token| attribute_token_conflicts_with_managed_policy(token, &macros));
        if has_conflict {
            conflict = Some((index + 1, line.trim().to_owned()));
        } else if matches!(
            unquoted.as_deref(),
            Some(".engram/**" | "/.engram/**" | "*")
        ) && tokens.contains(&"text")
            && tokens.contains(&"eol=lf")
            && tokens.contains(&"-filter")
            && tokens.contains(&"diff")
            && tokens.contains(&"merge")
            && tokens.contains(&"-working-tree-encoding")
            && tokens.contains(&"-ident")
        {
            conflict = None;
        }
    }
    if let Some((line_no, rule)) = conflict {
        return Err(anyhow::anyhow!(
            "common Git info/attributes line {line_no} ({rule:?}) conflicts with data-worktree managed LF attribute policy for .engram/**; resolve the conflicting rule in common info/attributes before retrying task-sync data-init"
        ));
    }
    Ok(())
}

fn split_gitattribute_line(line: &str) -> (&str, &str) {
    let trimmed = line.trim_start_matches([' ', '\t']);
    if let Some(after_open) = trimmed.strip_prefix('"') {
        let mut escaped = false;
        for (idx, ch) in after_open.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                let end = idx + 2;
                return (&trimmed[..end], trimmed[end..].trim_start());
            }
        }
    }
    let split = trimmed
        .find(|ch: char| ch.is_ascii_whitespace())
        .unwrap_or(trimmed.len());
    (&trimmed[..split], trimmed[split..].trim_start())
}

fn unquote_gitattribute_pattern(pattern: &str) -> Option<String> {
    let Some(rest) = pattern.strip_prefix('"') else {
        return Some(pattern.to_owned());
    };
    let inner = rest.strip_suffix('"')?;
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return None,
            b'\\' => {
                i += 1;
                let esc = *bytes.get(i)?;
                let decoded = match esc {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b'f' => 0x0c,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'v' => 0x0b,
                    b'\\' => b'\\',
                    b'"' => b'"',
                    b'0'..=b'3' => {
                        let d1 = *bytes.get(i + 1)?;
                        let d2 = *bytes.get(i + 2)?;
                        if !(b'0'..=b'7').contains(&d1) || !(b'0'..=b'7').contains(&d2) {
                            return None;
                        }
                        i += 2;
                        ((esc - b'0') << 6) | ((d1 - b'0') << 3) | (d2 - b'0')
                    }
                    _ => return None,
                };
                out.push(decoded);
            }
            byte => out.push(byte),
        }
        i += 1;
    }
    if out.contains(&0) {
        return None;
    }
    String::from_utf8(out).ok()
}

fn pattern_disjoint_from_engram(pattern: &str) -> bool {
    let stripped = pattern.strip_prefix('/').unwrap_or(pattern);
    if let Some((first, _)) = stripped.split_once('/') {
        return !first.is_empty()
            && !first.contains(['*', '?', '[', '\\'])
            && !first.eq_ignore_ascii_case(".engram");
    }
    if let Some(ext) = stripped.strip_prefix("*.") {
        return !ext.is_empty()
            && !ext.contains(['*', '?', '[', '\\', '.'])
            && !ext.eq_ignore_ascii_case("json");
    }
    !stripped.is_empty()
        && !stripped.contains(['*', '?', '[', '\\'])
        && !stripped.eq_ignore_ascii_case(".gitignore")
        && !stripped.eq_ignore_ascii_case(".gitattributes")
        && !stripped.to_ascii_lowercase().ends_with(".json")
}

fn attribute_token_conflicts_with_managed_policy(token: &str, macros: &BTreeSet<String>) -> bool {
    if matches!(
        token,
        "text"
            | "eol=lf"
            | "-filter"
            | "!filter"
            | "diff"
            | "merge"
            | "-working-tree-encoding"
            | "!working-tree-encoding"
            | "-ident"
            | "!ident"
    ) {
        return false;
    }
    let bare = token.trim_start_matches(['-', '!']);
    let name = bare.split_once('=').map_or(bare, |(name, _)| name);
    matches!(
        name,
        "text"
            | "eol"
            | "binary"
            | "crlf"
            | "filter"
            | "diff"
            | "merge"
            | "working-tree-encoding"
            | "ident"
    ) || macros.contains(name)
}

fn format_attributes_file_path(path: &Path) -> Result<String> {
    let absolute = std::path::absolute(path)
        .context("data-worktree attributes file has no supported Git path spelling")?;
    let plain = crate::task_sync::git::plain_path(&absolute)
        .context("data-worktree attributes file has no supported Git path spelling")?;
    let text = plain
        .to_str()
        .context("data-worktree attributes file path is not Unicode")?;
    ensure!(
        !text.is_empty() && !text.starts_with('~') && !text.contains(['\0', '\r', '\n']),
        "data-worktree attributes file has no supported Git path spelling"
    );
    #[cfg(windows)]
    let normalized = text.replace('\\', "/");
    #[cfg(not(windows))]
    let normalized = text.to_owned();
    Ok(normalized)
}

fn empty_tree_oid(checkout: &Path) -> Result<&'static str> {
    let format = query(checkout, &["rev-parse", "--show-object-format"], false)?;
    match format.as_slice() {
        b"sha1\n" | b"sha1\r\n" => Ok(EMPTY_TREE_SHA1),
        b"sha256\n" | b"sha256\r\n" => Ok(EMPTY_TREE_SHA256),
        other => Err(anyhow::anyhow!(
            "unsupported Git object format: {:?}",
            String::from_utf8_lossy(other)
        )),
    }
}

fn ensure_worktree_config_value(checkout: &Path, key: &str, expected: &str) -> Result<()> {
    let configured = query(checkout, &["config", "--worktree", "--get-all", key], true)?;
    let existing: Vec<&str> = std::str::from_utf8(&configured)
        .with_context(|| format!("data-worktree {key} is not UTF-8"))?
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.is_empty())
        .collect();
    if existing.is_empty() {
        query(checkout, &["config", "--worktree", key, expected], false)?;
        return Ok(());
    }
    ensure!(
        existing.len() == 1 && existing[0] == expected,
        "data worktree already sets {key} to {existing:?}; expected {expected:?}; resolve the conflicting worktree attribute configuration before retrying task-sync data-init"
    );
    Ok(())
}

struct TrackedBlob {
    mode: String,
    path: String,
    oid: String,
    size: u64,
}

struct TrackedEngram {
    blobs: Vec<TrackedBlob>,
}

fn tracked_engram_blobs(checkout: &Path, head: &str) -> Result<TrackedEngram> {
    let listing = crate::task_sync::git::query_listing(
        checkout,
        &["ls-tree", "-r", "-z", "--long", head, "--", ".engram"],
        QUERY_BOUND,
        crate::task_sync::git::MAX_LISTING_BYTES,
    )?;
    let mut blobs = Vec::new();
    for record in listing
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
    {
        let (header, path) = std::str::from_utf8(record)
            .context("tracked data-branch path is not UTF-8")?
            .split_once('\t')
            .context("tracked data-branch entry is missing its path")?;
        let mut fields = header.split_ascii_whitespace();
        let mode = fields.next();
        let kind = fields.next();
        let oid = fields.next();
        let size = fields.next();
        if kind == Some("blob")
            && let (Some(mode), Some(oid), Some(size)) = (mode, oid, size)
        {
            let size = size
                .parse::<u64>()
                .context("tracked data-branch blob size is invalid")?;
            blobs.push(TrackedBlob {
                mode: mode.to_owned(),
                path: path.to_owned(),
                oid: oid.to_owned(),
                size,
            });
        }
    }
    Ok(TrackedEngram { blobs })
}

fn verify_lf_attributes_effective(checkout: &Path, tracked: &[TrackedBlob]) -> Result<()> {
    let mut paths = BTreeSet::new();
    for probe in ATTRIBUTE_PROBES {
        paths.insert(probe);
    }
    for blob in tracked {
        paths.insert(blob.path.as_str());
    }
    let paths: Vec<&str> = paths.into_iter().collect();
    for chunk in paths.chunks(128) {
        let mut args = Vec::with_capacity(chunk.len() + MANAGED_ATTRIBUTES.len() + 3);
        args.extend(["check-attr", "-z"]);
        args.extend(MANAGED_ATTRIBUTES.iter().map(|(name, _)| *name));
        args.push("--");
        args.extend(chunk.iter().copied());
        let output = query(checkout, &args, false)?;
        let fields: Vec<_> = output.split(|byte| *byte == 0).collect();
        ensure!(
            fields.last() == Some(&&b""[..])
                && fields.len() - 1 == chunk.len() * MANAGED_ATTRIBUTES.len() * 3,
            "malformed Git attribute result"
        );
        let mut records = fields[..fields.len() - 1].as_chunks::<3>().0.iter();
        for path in chunk {
            for (attr_name, expected_value) in MANAGED_ATTRIBUTES {
                let record = records
                    .next()
                    .with_context(|| format!("incomplete Git {attr_name} attribute result"))?;
                ensure!(
                    record[0] == path.as_bytes() && record[1] == attr_name.as_bytes(),
                    "misrouted Git attribute result"
                );
                ensure!(
                    record[2] == expected_value,
                    "local data-worktree managed LF attribute policy did not take effect for {path}: {attr_name}={:?} (expected {:?}); resolve conflicting Git attribute overrides (for example in info/attributes), then retry task-sync data-init",
                    String::from_utf8_lossy(record[2]),
                    String::from_utf8_lossy(expected_value),
                );
            }
        }
    }
    Ok(())
}

fn committed_file_limit(path: &str) -> Result<usize> {
    if path.starts_with(".engram/evidence/") {
        Ok(crate::task_sync::evidence::limits::MAX_PACK_BYTES)
    } else {
        usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES)
            .context("task-sync file byte limit overflows usize")
    }
}

struct CrlfCandidate<'a> {
    blob: &'a TrackedBlob,
    disk_limit: usize,
    has_exec_bit: bool,
}

fn check_no_existing_crlf_engram_files(
    checkout: &Path,
    data_git_directory: &Path,
    data_admin: &PrivateDirectory,
    tracked: &TrackedEngram,
) -> Result<()> {
    let root = PrivateDirectory::open(checkout)?;
    let mut crlf_candidates: Vec<CrlfCandidate<'_>> = Vec::new();
    let mut tracked_paths: BTreeSet<&str> = BTreeSet::new();
    for blob in &tracked.blobs {
        tracked_paths.insert(blob.path.as_str());
        let committed_limit = committed_file_limit(&blob.path)?;
        let disk_limit = committed_limit.saturating_mul(2);
        if let Some(scan) = scan_confined_for_crlf(&root, &blob.path, disk_limit)?
            && scan.has_crlf
        {
            crlf_candidates.push(CrlfCandidate {
                blob,
                disk_limit,
                has_exec_bit: scan.has_exec_bit,
            });
        }
    }
    let staged_raw = query(
        checkout,
        &[
            "diff-index",
            "--cached",
            "--name-only",
            "-z",
            "HEAD",
            "--",
            ".engram",
        ],
        false,
    )?;
    let staged: BTreeSet<&str> = staged_raw
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(std::str::from_utf8)
        .collect::<std::result::Result<_, _>>()
        .context("staged data-branch path is not UTF-8")?;
    let mut modified_or_staged_crlf: Vec<&str> = Vec::new();
    for path in &staged {
        if !tracked_paths.contains(path) {
            let disk_limit = committed_file_limit(path)?.saturating_mul(2);
            if scan_confined_for_crlf(&root, path, disk_limit)?.is_some_and(|scan| scan.has_crlf) {
                modified_or_staged_crlf.push(path);
            }
        }
    }
    if crlf_candidates.is_empty() && modified_or_staged_crlf.is_empty() {
        remove_crlf_restore_list(data_admin)?;
        return Ok(());
    }
    let overrides = super::filter_and_merge_overrides_in(checkout)?;
    let mut diff_args: Vec<&str> = overrides.iter().map(String::as_str).collect();
    diff_args.extend(["diff-files", "--raw", "--no-renames", "-z", "--", ".engram"]);
    let diff_files_raw = query(checkout, &diff_args, false)?;
    let mode_changed = parse_mode_changed_paths(&diff_files_raw)?;
    let mut unmodified_crlf = Vec::new();
    let mut oversized_crlf = Vec::new();
    classify_crlf_candidates(
        checkout,
        &root,
        &crlf_candidates,
        &staged,
        &mode_changed,
        &mut unmodified_crlf,
        &mut modified_or_staged_crlf,
        &mut oversized_crlf,
    )?;
    if !modified_or_staged_crlf.is_empty() {
        remove_crlf_restore_list(data_admin)?;
        let sample = format_path_sample(&modified_or_staged_crlf);
        return Err(anyhow::anyhow!(
            "existing data worktree has locally modified, mode-changed, or staged CRLF files ({sample}); the worktree-local LF attribute policy is now installed; preserve and convert those edits to LF before retrying task-sync data-init"
        ));
    }
    if !oversized_crlf.is_empty() {
        remove_crlf_restore_list(data_admin)?;
        let sample = format_path_sample(&oversized_crlf);
        return Err(anyhow::anyhow!(
            "existing data worktree has CRLF files whose committed blobs exceed the supported size limit ({sample}); the worktree-local LF attribute policy is now installed; inspect and convert or replace those files before retrying task-sync data-init"
        ));
    }
    if !unmodified_crlf.is_empty() {
        let sample = format_path_sample(&unmodified_crlf);
        let checkout_display =
            crate::task_sync::git::plain_path(checkout).unwrap_or_else(|| checkout.to_path_buf());
        write_crlf_restore_list(data_admin, &unmodified_crlf)?;
        let list_path = data_git_directory.join(CRLF_RESTORE_LIST_NAME);
        let list_display =
            crate::task_sync::git::plain_path(&list_path).unwrap_or_else(|| list_path.clone());
        let noun = if unmodified_crlf.len() == 1 {
            "file"
        } else {
            "files"
        };
        let remedy = format!(
            "remove only the {} verified unmodified CRLF {noun} listed as NUL-separated paths in \"{}\" and run git --literal-pathspecs -C \"{}\" checkout HEAD --pathspec-from-file=\"{}\" --pathspec-file-nul",
            unmodified_crlf.len(),
            list_display.display(),
            checkout_display.display(),
            list_display.display()
        );
        return Err(anyhow::anyhow!(
            "existing data worktree still has CRLF line endings from an earlier checkout ({sample}); the worktree-local LF attribute policy is now installed; {remedy}, then retry task-sync data-init"
        ));
    }
    remove_crlf_restore_list(data_admin)?;
    Ok(())
}

fn write_crlf_restore_list(data_admin: &PrivateDirectory, paths: &[&str]) -> Result<()> {
    let mut payload = Vec::new();
    for path in paths {
        ensure!(
            !path.contains('\0'),
            "verified restore path contains an embedded NUL byte"
        );
        payload.extend_from_slice(path.as_bytes());
        payload.push(0);
    }
    ensure!(
        (payload.len() as u64) <= crate::task_sync::git::MAX_LISTING_BYTES,
        "verified CRLF restore path list exceeds safety bound"
    );
    let mut options = cap_std::fs::OpenOptions::new();
    options
        .write(true)
        .create(true)
        .truncate(true)
        .follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = data_admin
        .dir()
        .open_with(CRLF_RESTORE_LIST_NAME, &options)?
        .into_std();
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file(),
        "CRLF restore path list must be an ordinary file"
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            metadata.file_attributes() & 0x400 == 0,
            "CRLF restore path list is a reparse point"
        );
    }
    file.write_all(&payload)?;
    crate::durability::sync_file(&file)?;
    Ok(())
}

fn remove_crlf_restore_list(data_admin: &PrivateDirectory) -> Result<()> {
    let name = Path::new(CRLF_RESTORE_LIST_NAME);
    match data_admin.dir().symlink_metadata(name) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(meta) => {
            ensure!(
                meta.is_file() && !meta.file_type().is_symlink(),
                "CRLF restore path list must be an ordinary file"
            );
            data_admin.dir().remove_file(name)?;
            Ok(())
        }
    }
}

fn parse_mode_changed_paths(raw: &[u8]) -> Result<BTreeSet<&str>> {
    let mut changed = BTreeSet::new();
    let fields: Vec<&[u8]> = raw.split(|byte| *byte == 0).collect();
    let effective = match fields.last() {
        Some([]) => &fields[..fields.len() - 1],
        _ => &fields[..],
    };
    ensure!(
        effective.len().is_multiple_of(2),
        "malformed Git diff-files --raw -z output"
    );
    for pair in effective.as_chunks::<2>().0 {
        let header =
            std::str::from_utf8(pair[0]).context("Git diff-files header is not valid UTF-8")?;
        let path =
            std::str::from_utf8(pair[1]).context("Git diff-files path is not valid UTF-8")?;
        let rest = header
            .strip_prefix(':')
            .context("Git diff-files header is missing leading ':'")?;
        let mut parts = rest.split_ascii_whitespace();
        let src_mode = parts
            .next()
            .context("Git diff-files header missing src mode")?;
        let dst_mode = parts
            .next()
            .context("Git diff-files header missing dst mode")?;
        if src_mode != dst_mode || dst_mode != "100644" {
            changed.insert(path);
        }
    }
    Ok(changed)
}

#[allow(clippy::too_many_arguments)]
fn classify_crlf_candidates<'a>(
    checkout: &Path,
    root: &PrivateDirectory,
    candidates: &[CrlfCandidate<'a>],
    staged: &BTreeSet<&str>,
    mode_changed: &BTreeSet<&str>,
    unmodified_crlf: &mut Vec<&'a str>,
    modified_or_staged_crlf: &mut Vec<&'a str>,
    oversized_crlf: &mut Vec<&'a str>,
) -> Result<()> {
    const MAX_BATCH_BODY_BYTES: u64 = crate::task_sync::evidence::limits::MAX_PACK_BYTES as u64;
    const MAX_BATCH_ITEMS: usize = 1024;
    let mut cursor = 0;
    while cursor < candidates.len() {
        let mut batch = Vec::new();
        let mut batch_bytes = 0_u64;
        while cursor < candidates.len() && batch.len() < MAX_BATCH_ITEMS {
            let candidate = &candidates[cursor];
            let blob = candidate.blob;
            let committed_limit = committed_file_limit(&blob.path)? as u64;
            if blob.size > committed_limit {
                oversized_crlf.push(blob.path.as_str());
                cursor += 1;
                continue;
            }
            if !batch.is_empty() && batch_bytes.saturating_add(blob.size) > MAX_BATCH_BODY_BYTES {
                break;
            }
            batch.push(candidate);
            batch_bytes = batch_bytes.saturating_add(blob.size);
            cursor += 1;
        }
        if batch.is_empty() {
            continue;
        }
        let mut input = Vec::with_capacity(batch.len() * 65);
        for candidate in &batch {
            crate::task_sync::ledger::oid(&candidate.blob.oid)?;
            input.extend_from_slice(candidate.blob.oid.as_bytes());
            input.push(b'\n');
        }
        let output_limit = batch_bytes
            .saturating_add((batch.len() as u64).saturating_mul(128))
            .saturating_add(64);
        let output = crate::task_sync::git::batch_blobs_observed(
            checkout,
            &input,
            QUERY_BOUND,
            output_limit,
            crate::task_sync::git::QueryStderrPolicy::RequireEmpty,
            false,
        )?;
        let mut offset = 0_usize;
        for candidate in batch {
            let blob = candidate.blob;
            let newline = output[offset..]
                .iter()
                .position(|byte| *byte == b'\n')
                .context("incomplete Git batch blob header")?;
            let header = std::str::from_utf8(&output[offset..offset + newline])
                .context("Git batch blob header is not UTF-8")?;
            offset += newline + 1;
            let mut parts = header.split_ascii_whitespace();
            let got_oid = parts.next();
            let got_kind = parts.next();
            let got_size = parts
                .next()
                .and_then(|size| size.parse::<usize>().ok())
                .context("malformed Git batch blob size")?;
            ensure!(
                got_oid == Some(blob.oid.as_str())
                    && got_kind == Some("blob")
                    && parts.next().is_none()
                    && offset + got_size < output.len()
                    && output[offset + got_size] == b'\n',
                "unexpected Git batch blob record for {}",
                blob.path
            );
            let committed = &output[offset..offset + got_size];
            offset += got_size + 1;
            if committed.windows(2).any(|pair| pair == b"\r\n") {
                continue;
            }
            if blob.mode != "100644"
                || staged.contains(blob.path.as_str())
                || mode_changed.contains(blob.path.as_str())
                || candidate.has_exec_bit
                || committed.contains(&0)
            {
                modified_or_staged_crlf.push(blob.path.as_str());
                continue;
            }
            let Some(disk_bytes) = read_confined_relative(root, &blob.path, candidate.disk_limit)?
            else {
                continue;
            };
            if strip_crlf(&disk_bytes) == committed {
                unmodified_crlf.push(blob.path.as_str());
            } else {
                modified_or_staged_crlf.push(blob.path.as_str());
            }
        }
        ensure!(
            offset == output.len(),
            "trailing bytes in Git batch blob response"
        );
    }
    Ok(())
}

struct CrlfScan {
    has_crlf: bool,
    has_exec_bit: bool,
}

fn scan_confined_for_crlf(
    root: &PrivateDirectory,
    relative: &str,
    limit: usize,
) -> Result<Option<CrlfScan>> {
    let Some((parent_dir, leaf)) = open_confined_parent(root, relative)? else {
        return Ok(None);
    };
    let leaf_path = Path::new(leaf);
    let has_exec_bit = match parent_dir.dir().symlink_metadata(leaf_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(meta) => {
            ensure!(
                meta.is_file() && !meta.file_type().is_symlink() && meta.len() <= limit as u64,
                "data file {relative} must be an ordinary bounded file (limit {limit} bytes)"
            );
            #[cfg(unix)]
            {
                use cap_std::fs::MetadataExt;
                (meta.mode() & 0o111) != 0
            }
            #[cfg(not(unix))]
            {
                false
            }
        }
    };
    let mut file = parent_dir.open_file(leaf_path, false, false)?;
    let mut buffer = [0_u8; 8192];
    let mut total = 0_usize;
    let mut prev_cr = false;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(Some(CrlfScan {
                has_crlf: false,
                has_exec_bit,
            }));
        }
        total = total.saturating_add(read);
        ensure!(
            total <= limit,
            "data file {relative} grew past its byte bound ({limit} bytes)"
        );
        let chunk = &buffer[..read];
        if (prev_cr && chunk[0] == b'\n') || chunk.windows(2).any(|pair| pair == b"\r\n") {
            return Ok(Some(CrlfScan {
                has_crlf: true,
                has_exec_bit,
            }));
        }
        prev_cr = chunk[read - 1] == b'\r';
    }
}

fn open_confined_parent<'a>(
    root: &PrivateDirectory,
    relative: &'a str,
) -> Result<Option<(PrivateDirectory, &'a str)>> {
    let mut parts = relative.split('/').peekable();
    let mut current: Option<PrivateDirectory> = None;
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return Ok(Some((current.unwrap_or_else(|| root.clone()), part)));
        }
        let next = match current.as_ref().unwrap_or(root).child(Path::new(part)) {
            Ok(child) => child,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        current = Some(next);
    }
    Ok(None)
}

fn read_confined_relative(
    root: &PrivateDirectory,
    relative: &str,
    limit: usize,
) -> Result<Option<Vec<u8>>> {
    let Some((parent_dir, leaf)) = open_confined_parent(root, relative)? else {
        return Ok(None);
    };
    parent_dir.read_bounded_up_to(Path::new(leaf), limit)
}

fn strip_crlf(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
            out.push(b'\n');
            index += 2;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    out
}

fn format_path_sample(paths: &[&str]) -> String {
    const LIMIT: usize = 5;
    if paths.len() <= LIMIT {
        paths.join(", ")
    } else {
        format!(
            "{} (+{} more)",
            paths[..LIMIT].join(", "),
            paths.len() - LIMIT
        )
    }
}

fn last_effective_rule(bytes: &[u8]) -> Option<&[u8]> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    bytes.split(|byte| *byte == b'\n').rev().find_map(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.iter().all(u8::is_ascii_whitespace) || line.starts_with(b"#") {
            None
        } else {
            Some(line)
        }
    })
}

fn append_info_rule(
    admin: &PrivateDirectory,
    file_name: &str,
    rule: &[u8],
    label: &str,
    skip_if_last_effective_rule: Option<&[u8]>,
) -> Result<()> {
    let info = match admin.child(Path::new("info")) {
        Ok(info) => info,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            admin.create_child(Path::new("info"))?
        }
        Err(error) => return Err(error),
    };
    // Append, never replace or truncate the operator's local rules. A no-follow
    // retained handle prevents a linked info file from redirecting the write.
    let mut options = cap_std::fs::OpenOptions::new();
    options
        .read(true)
        .append(true)
        .create(true)
        .follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = info.dir().open_with(file_name, &options)?.into_std();
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= 64 * 1024,
        "{label} must be an ordinary file within 64 KiB"
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            metadata.file_attributes() & 0x400 == 0,
            "{label} is a reparse point"
        );
    }
    let mut before = Vec::new();
    (&file).take(64 * 1024 + 1).read_to_end(&mut before)?;
    ensure!(before.len() <= 64 * 1024, "{label} grew past its bound");
    if let Some(expected) = skip_if_last_effective_rule
        && last_effective_rule(&before) == Some(expected)
    {
        return Ok(());
    }
    ensure!(
        before.len() + usize::from(!before.is_empty() && !before.ends_with(b"\n")) + rule.len()
            <= 64 * 1024,
        "{label} has no room for the data-worktree rule within 64 KiB"
    );
    if !before.is_empty() && !before.ends_with(b"\n") {
        file.write_all(b"\n")?;
    }
    file.write_all(rule)?;
    crate::durability::sync_file(&file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mode_changed_paths_detects_unstaged_mode_and_type_changes() {
        let raw = concat!(
            ":100644 100644 1111111111111111111111111111111111111111 0000000000000000000000000000000000000000 M\0",
            ".engram/project.json\0",
            ":100644 100755 2222222222222222222222222222222222222222 0000000000000000000000000000000000000000 M\0",
            ".engram/memories/rule/head.json\0",
            ":100644 120000 3333333333333333333333333333333333333333 0000000000000000000000000000000000000000 T\0",
            ".engram/tasks/00000000-0000-7000-8000-000000000001.json\0",
        )
        .as_bytes();
        let changed = parse_mode_changed_paths(raw).unwrap();
        assert_eq!(
            changed,
            BTreeSet::from([
                ".engram/memories/rule/head.json",
                ".engram/tasks/00000000-0000-7000-8000-000000000001.json",
            ])
        );
    }

    #[test]
    fn parse_git_version_requires_2_43_for_attr_tree() {
        assert!(parse_git_version_at_least(b"git version 2.42.0\n", (2, 43)).is_err());
        assert!(parse_git_version_at_least(b"git version 2.42.1.windows.1\n", (2, 43)).is_err());
        assert!(parse_git_version_at_least(b"git version 2.43.0\n", (2, 43)).is_ok());
        assert!(parse_git_version_at_least(b"git version 2.51.2.windows.1\n", (2, 43)).is_ok());
        assert!(parse_git_version_at_least(b"git version 3.0.0\n", (2, 43)).is_ok());
        assert!(parse_git_version_at_least(b"unexpected\n", (2, 43)).is_err());
    }

    #[test]
    fn quoted_gitattribute_patterns_classify_disjoint_and_overlapping_prefixes() {
        let (pattern, attrs) = split_gitattribute_line("\"test data/**\" filter=lfs");
        assert_eq!(pattern, "\"test data/**\"");
        assert_eq!(attrs, "filter=lfs");
        let unquoted = unquote_gitattribute_pattern(pattern).unwrap();
        assert_eq!(unquoted, "test data/**");
        assert!(pattern_disjoint_from_engram(&unquoted));

        let (slash_pattern, _) = split_gitattribute_line("\"/test\\040data/**\" filter=lfs");
        assert!(
            unquote_gitattribute_pattern(slash_pattern)
                .as_deref()
                .is_some_and(pattern_disjoint_from_engram)
        );

        let (adjacent_pattern, adjacent_attrs) =
            split_gitattribute_line("\".engram/memories/shared/**\"eol=crlf");
        assert_eq!(adjacent_pattern, "\".engram/memories/shared/**\"");
        assert_eq!(adjacent_attrs, "eol=crlf");
        assert!(
            !unquote_gitattribute_pattern(adjacent_pattern)
                .as_deref()
                .is_some_and(pattern_disjoint_from_engram)
        );

        for overlapping in [
            "\"\\056engram/**\"",
            "\"\\057.engram/**\"",
            "\"\\052/**\"",
            "\"[.]engram/**\"",
            "\"unterminated",
            "\"bad\\x20/**\"",
        ] {
            assert!(
                !unquote_gitattribute_pattern(overlapping)
                    .as_deref()
                    .is_some_and(pattern_disjoint_from_engram),
                "expected {overlapping} to remain conservatively non-disjoint"
            );
        }
    }
}

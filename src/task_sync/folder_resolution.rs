//! Local comparison input for importing agent-resolved task text.

use std::{
    collections::{BTreeMap, btree_map::Entry},
    fmt::{self, Write as _},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de};

use super::{TaskDocument, directory, ledger, setup::PrivateDirectory};
use crate::WorkId;

// Decoding and re-encoding Git documents can add normalized fields. Allow
// twice the folder's bounds per normalized side. Terminal escaping can
// turn one JSON byte into six, and each row also carries its identifiers.
const MAX_OPERAND_BYTES: u64 = 2 * directory::MAX_FILE_BYTES;
const MAX_SIDE_BYTES: usize = 2 * directory::MAX_TREE_BYTES;
const MAX_OPERAND_WIRE_BYTES: u64 = 6 * MAX_OPERAND_BYTES;
const MAX_MANIFEST_BYTES: u64 = 6 * (3 * MAX_SIDE_BYTES as u64 + 256 * directory::MAX_TASKS as u64);

/// Exactly the operands shown for one overlapping edit. A null operand
/// means that side has no task document.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TaskTextOverlap {
    pub task: WorkId,
    pub incoming_commit: String,
    pub base: Option<TaskDocument>,
    pub local: Option<TaskDocument>,
    pub incoming: Option<TaskDocument>,
}

/// One pre-merge export snapshot. A live claim stops the plan, but
/// keeps the local and agreed operands for comparison after the read.
#[derive(Default)]
pub(crate) struct PendingPlanning {
    pub released: Vec<ReleasedTask>,
    pub active: Option<Box<TaskTextOverlap>>,
}

/// Captured together on one SQLite snapshot. Comparison can retain
/// notes and activity that the export profile excludes.
#[derive(Debug)]
pub(crate) struct ReleasedTask {
    pub comparison: TaskTextOverlap,
    pub publication: TaskDocument,
}

/// The ordinary Git commit containing the agent's resolved task documents
/// and the comparisons that authorise replacing the corresponding local text.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskTextResolution {
    pub resolved_commit: String,
    #[serde(deserialize_with = "read_overlaps")]
    pub overlaps: Vec<TaskTextOverlap>,
}

/// Typed comparisons captured by ordinary sync for a caller-selected directory.
pub struct TaskComparisonOutput {
    directory: PathBuf,
    groups: BTreeMap<String, ComparisonGroup>,
    pub(crate) git_conflicts: Option<Vec<super::git::GitTaskConflict>>,
    pub(crate) validation_detail: Option<String>,
}

#[derive(Default)]
struct ComparisonGroup {
    budget: ComparisonBudget,
    overlaps: BTreeMap<WorkId, TaskTextOverlap>,
}

impl TaskComparisonOutput {
    /// Select a new output directory. Its parent must already exist.
    #[must_use]
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            groups: BTreeMap::new(),
            git_conflicts: None,
            validation_detail: None,
        }
    }

    // A continuation must never overwrite a previous comparison. Use
    // the same caller-selected parent, with a fresh name for each retry.
    pub(crate) fn next_directory(&self) -> PathBuf {
        self.directory
            .with_file_name(format!("engram-comparison-{}", uuid::Uuid::new_v4()))
    }

    pub(crate) fn validate_destination(&mut self, data_root: &Path) -> Result<()> {
        let path = std::path::absolute(&self.directory)?;
        let parent = path.parent().context("comparison output parent missing")?;
        let name = path
            .file_name()
            .context("comparison output directory name missing")?;
        PrivateDirectory::open(parent)?;
        let path = parent.canonicalize()?.join(name);
        let forbidden = match data_root.canonicalize() {
            Ok(root) => root,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let root_abs = std::path::absolute(data_root)?;
                let root_parent = root_abs.parent().context("data worktree parent missing")?;
                let root_name = root_abs.file_name().context("data worktree name missing")?;
                root_parent.canonicalize()?.join(root_name)
            }
            Err(error) => return Err(error.into()),
        };
        ensure!(
            !path.starts_with(&forbidden),
            "the comparison output directory must be outside the data worktree"
        );
        match path.symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
            Ok(_) => anyhow::bail!("comparison output directory already exists"),
        }
        self.directory = path;
        Ok(())
    }

    pub(crate) fn record(&mut self, overlaps: Vec<TaskTextOverlap>) -> Result<()> {
        let Some(first) = overlaps.first() else {
            return Ok(());
        };
        let parent = &first.incoming_commit;
        let group = self.groups.entry(parent.clone()).or_default();
        let mut budget = group.budget;
        for overlap in &overlaps {
            ensure!(
                &overlap.incoming_commit == parent,
                "comparisons name different incoming commits"
            );
            if !group.overlaps.contains_key(&overlap.task) {
                budget.charge(overlap, false)?;
            }
        }
        group.budget = budget;
        for overlap in overlaps {
            if let Entry::Vacant(entry) = group.overlaps.entry(overlap.task) {
                entry.insert(overlap);
            }
        }
        Ok(())
    }

    /// Write each captured comparison as base, local and incoming files,
    /// followed by a resolution manifest template for that incoming commit.
    /// An absent document has no file and is null in the manifest.
    /// Isolated Git comparisons and validation details go at the root.
    ///
    /// # Errors
    /// Refuses an existing destination and propagates file or encoding errors.
    pub fn write(&self) -> Result<bool> {
        #[derive(Serialize)]
        struct Template<'a> {
            resolved_commit: &'static str,
            overlaps: Vec<&'a TaskTextOverlap>,
        }

        if self.git_conflicts.is_none()
            && self.validation_detail.is_none()
            && self.groups.values().all(|group| group.overlaps.is_empty())
        {
            return Ok(false);
        }
        let base = std::path::absolute(&self.directory)?;
        let parent =
            PrivateDirectory::open(base.parent().context("comparison output parent missing")?)?;
        let output = parent.create_child(Path::new(
            base.file_name()
                .context("comparison output directory name missing")?,
        ))?;
        if let Some(rows) = &self.git_conflicts {
            write_json(&output, "git_task_conflicts.json", rows)?;
        }
        if let Some(detail) = &self.validation_detail {
            write_json(&output, "validation.json", detail)?;
        }
        for (commit, group) in self
            .groups
            .iter()
            .filter(|(_, group)| !group.overlaps.is_empty())
        {
            let folder = output.create_child(Path::new(commit))?;
            let base = folder.create_child(Path::new("base"))?;
            let local = folder.create_child(Path::new("local"))?;
            let incoming = folder.create_child(Path::new("incoming"))?;
            for overlap in group.overlaps.values() {
                let name = format!("{}.json", overlap.task.0);
                for (directory, document) in [
                    (&base, &overlap.base),
                    (&local, &overlap.local),
                    (&incoming, &overlap.incoming),
                ] {
                    if let Some(document) = document {
                        let bytes = super::pretty(document)?;
                        directory
                            .open_file(Path::new(&name), true, true)?
                            .write_all(&bytes)?;
                    }
                }
            }
            write_json(
                &folder,
                "resolution.json",
                &Template {
                    resolved_commit: "",
                    overlaps: group.overlaps.values().collect(),
                },
            )?;
        }
        Ok(true)
    }
}

fn write_json(directory: &PrivateDirectory, name: &str, value: &impl Serialize) -> Result<()> {
    let mut file = BufWriter::new(directory.open_file(Path::new(name), true, true)?);
    // Compact encoding keeps the generated manifest within the same wire
    // bounds as the admitted task documents.
    serde_json::to_writer(&mut file, value)?;
    file.write_all(b"\n")?;
    Ok(file.flush()?)
}

impl TaskTextResolution {
    /// Read the caller-selected local comparison file.
    ///
    /// # Errors
    /// Refuses unsafe, oversized or malformed files.
    pub fn read(path: &Path) -> Result<Self> {
        let path = std::path::absolute(path)?;
        let directory =
            PrivateDirectory::open(path.parent().context("task resolution parent missing")?)?;
        let name = Path::new(
            path.file_name()
                .context("task resolution filename missing")?,
        );
        let file = directory
            .open_file(name, false, false)
            .context("open the task resolution file")?;
        ensure!(
            file.metadata()?.len() <= MAX_MANIFEST_BYTES,
            "task resolution exceeds its encoded file byte limit"
        );
        Ok(serde_json::from_reader(ResolutionInput::new(
            BufReader::new(file),
        ))?)
    }
}

fn read_overlaps<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<TaskTextOverlap>, D::Error> {
    struct Overlaps;

    impl<'de> de::Visitor<'de> for Overlaps {
        type Value = Vec<TaskTextOverlap>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an array of task text comparisons")
        }

        fn visit_seq<A: de::SeqAccess<'de>>(
            self,
            mut sequence: A,
        ) -> Result<Self::Value, A::Error> {
            let mut budget = ComparisonBudget::default();
            let mut overlaps = Vec::new();
            while let Some(overlap) = sequence.next_element()? {
                budget.charge(&overlap, false).map_err(de::Error::custom)?;
                overlaps.push(overlap);
            }
            Ok(overlaps)
        }
    }

    deserializer.deserialize_seq(Overlaps)
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ComparisonBudget {
    side_bytes: [usize; 3],
    rows: usize,
}

#[derive(Debug)]
pub(crate) struct ComparisonLimit(&'static str);

impl fmt::Display for ComparisonLimit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for ComparisonLimit {}

impl ComparisonBudget {
    pub(crate) fn charge(&mut self, overlap: &TaskTextOverlap, inline: bool) -> Result<()> {
        let mut sizes = self.side_bytes;
        let rows = self.rows + 1;
        ensure!(
            rows <= directory::MAX_TASKS,
            ComparisonLimit("too many task resolution comparisons")
        );
        ledger::oid(&overlap.incoming_commit)?;
        for (total, document) in
            sizes
                .iter_mut()
                .zip([&overlap.base, &overlap.local, &overlap.incoming])
        {
            let Some(document) = document else { continue };
            let mut size = JsonSize::default();
            serde_json::to_writer(&mut size, document)?;
            ensure!(
                size.0 as u64 <= MAX_OPERAND_BYTES,
                ComparisonLimit("task resolution operand exceeds 2 MiB")
            );
            *total += size.0;
            ensure!(
                *total <= MAX_SIDE_BYTES,
                ComparisonLimit("task resolution operands exceed 256 MiB on one side")
            );
        }
        // Inline receipts use single-line escaping. Bound its worst-case
        // expansion before keeping any operand for subsequent rendering.
        ensure!(
            !inline || 6 * (sizes.iter().sum::<usize>() + 256 * rows) <= 16 * 1024 * 1024,
            ComparisonLimit(
                "inline task comparisons exceed the receipt budget; use task-sync sync --comparison-dir"
            )
        );
        self.side_bytes = sizes;
        self.rows = rows;
        Ok(())
    }
}

#[derive(Default)]
struct JsonSize(usize);

impl Write for JsonSize {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// Bound the wire input while serde parses it. Delimiter tracking is only
// for charging limits: serde owns JSON validation. In a valid manifest
// a structured operand starts inside a comparison row. Serde also accepts
// positional arrays for structs, so both representations spend the budget.
struct ResolutionInput<R> {
    reader: R,
    position: u64,
    depth: usize,
    operand_start: Option<u64>,
    string_start: Option<u64>,
    escaped: bool,
}

impl<R> ResolutionInput<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            position: 0,
            depth: 0,
            operand_start: None,
            string_start: None,
            escaped: false,
        }
    }
}

impl<R: Read> Read for ResolutionInput<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = self.reader.read(bytes)?;
        for &byte in &bytes[..count] {
            self.position += 1;
            if self.position > MAX_MANIFEST_BYTES {
                return Err(io::Error::other(
                    "task resolution exceeds its encoded file byte limit",
                ));
            }
            if self
                .operand_start
                .is_some_and(|start| self.position - start > MAX_OPERAND_WIRE_BYTES)
                || self
                    .string_start
                    .is_some_and(|start| self.position - start > MAX_OPERAND_WIRE_BYTES)
            {
                return Err(io::Error::other(
                    "task resolution operand exceeds its encoded byte limit",
                ));
            }
            if self.string_start.is_some() {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.string_start = None;
                }
                continue;
            }
            match byte {
                b'"' => self.string_start = Some(self.position),
                b'{' | b'[' => {
                    if self.depth == 3 {
                        self.operand_start = Some(self.position);
                    }
                    self.depth += 1;
                }
                b'}' | b']' => {
                    self.depth = self.depth.saturating_sub(1);
                    if self.depth == 3 {
                        self.operand_start = None;
                    }
                }
                _ => {}
            }
        }
        Ok(count)
    }
}

/// Preserve JSON string contents through the single-line terminal renderer.
pub(crate) fn terminal_json(overlaps: &[TaskTextOverlap]) -> Result<String> {
    let json = serde_json::to_string(overlaps)?;
    let mut escaped = String::with_capacity(json.len());
    for character in json.chars() {
        if character.is_ascii_graphic() {
            escaped.push(character);
        } else {
            for &unit in character.encode_utf16(&mut [0; 2]).iter() {
                write!(escaped, "\\u{unit:04x}")?;
            }
        }
    }
    Ok(escaped)
}

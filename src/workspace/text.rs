//! Three-way merges and unified diffs of text, performed by Git.
//!
//! Delivery merges a worker's result with concurrent edits in the user's
//! project. The SpecLM board merges a published version into a worker's copy
//! and renders the difference between two versions. Both use the sanitized
//! Git invocation in `git`.

use super::*;

/// Larger files are treated like binary files: never merged or diffed.
pub(crate) const MAX_TEXT_BYTES: u64 = 8 * 1024 * 1024;

const OURS_LABEL: &str = "yours";
const BASE_LABEL: &str = "base";
const THEIRS_LABEL: &str = "incoming";

/// Whether content can be merged and diffed line by line.
pub(crate) fn is_text(content: &[u8]) -> bool {
    content.len() as u64 <= MAX_TEXT_BYTES
        && !content.contains(&0)
        && std::str::from_utf8(content).is_ok()
}

/// Merge `candidate` into `current`, both derived from `base`. Returns `None`
/// when a file is not mergeable text or the changes overlap.
pub(super) fn merge_files(
    base: &Path,
    current: &Path,
    candidate: &Path,
) -> Result<Option<Vec<u8>>> {
    for path in [base, current, candidate] {
        if fs::metadata(path)?.len() > MAX_TEXT_BYTES {
            return Ok(None);
        }
        let content = fs::read(path)?;
        if content.contains(&0) || std::str::from_utf8(&content).is_err() {
            return Ok(None);
        }
    }
    let mut command = git::command();
    command
        .args(["merge-file", "--stdout", "--"])
        .arg(current)
        .arg(base)
        .arg(candidate);
    let output = git::execute(command, None)?;
    match output.status.code() {
        Some(0) => Ok(Some(output.stdout)),
        Some(1..=127) => Ok(None),
        _ => bail!(
            "three-way merge failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ),
    }
}

/// The outcome of merging two texts that share a base.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Merged {
    Clean(Vec<u8>),
    /// The overlapping regions, each showing both sides between Git's
    /// conflict markers.
    Conflict(String),
}

/// Merge `theirs` into `ours`, both derived from `base`. All three must be
/// text. Private working files are created under `scratch` and removed.
pub(crate) fn merge(scratch: &Path, base: &[u8], ours: &[u8], theirs: &[u8]) -> Result<Merged> {
    ensure!(
        [base, ours, theirs].into_iter().all(is_text),
        "three-way merge requires text"
    );
    let work = WorkDirectory::create(scratch)?;
    let (ours_file, base_file, theirs_file) = ("ours", "base", "theirs");
    work.write(ours_file, ours)?;
    work.write(base_file, base)?;
    work.write(theirs_file, theirs)?;
    let mut command = git::command();
    command
        .current_dir(&work.path)
        .args(["merge-file", "--stdout"])
        .args(["-L", OURS_LABEL, "-L", BASE_LABEL, "-L", THEIRS_LABEL])
        .args(["--", ours_file, base_file, theirs_file]);
    let output = git::execute(command, None)?;
    match output.status.code() {
        Some(0) => Ok(Merged::Clean(output.stdout)),
        Some(1..=127) => Ok(Merged::Conflict(conflict_regions(&output.stdout))),
        _ => bail!(
            "three-way merge failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ),
    }
}

/// The regions of a merge result that lie between Git's conflict markers.
/// Each region is introduced by the line before it, so it can be found.
fn conflict_regions(merged: &[u8]) -> String {
    let start = format!("<<<<<<< {OURS_LABEL}");
    let end = format!(">>>>>>> {THEIRS_LABEL}");
    let text = String::from_utf8_lossy(merged);
    let mut regions = String::new();
    let mut inside = false;
    let mut previous = None;
    for line in text.lines() {
        if line == start {
            inside = true;
            match previous {
                Some(previous) => regions.push_str(&format!("after the line: {previous}\n")),
                None => regions.push_str("at the start of the file:\n"),
            }
        }
        if inside {
            regions.push_str(line);
            regions.push('\n');
        } else {
            previous = Some(line);
        }
        if line == end {
            inside = false;
        }
    }
    regions
}

/// A unified diff from `old` to `new` with two lines of context. Git names
/// each hunk by the definition that encloses it. The result is empty when the
/// texts are equal and is cut after `max_lines` lines.
pub(crate) fn diff(
    scratch: &Path,
    old: &[u8],
    new: &[u8],
    old_label: &str,
    new_label: &str,
    max_lines: usize,
) -> Result<String> {
    ensure!(is_text(old) && is_text(new), "diff requires text");
    let work = WorkDirectory::create(scratch)?;
    work.write("old", old)?;
    work.write("new", new)?;
    let mut command = git::command();
    command.current_dir(&work.path).args([
        "diff",
        "--no-index",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--unified=2",
        "--",
        "old",
        "new",
    ]);
    let output = git::execute(command, None)?;
    match output.status.code() {
        Some(0) => return Ok(String::new()),
        Some(1) => {}
        _ => bail!("diff failed: {}", String::from_utf8_lossy(&output.stderr)),
    }
    // Git's header names the private working files; state the versions instead.
    let text = String::from_utf8_lossy(&output.stdout);
    let hunks: Vec<&str> = text
        .lines()
        .skip_while(|line| !line.starts_with("@@"))
        .collect();
    let mut result = format!("--- {old_label}\n+++ {new_label}\n");
    for line in hunks.iter().take(max_lines) {
        result.push_str(line);
        result.push('\n');
    }
    if hunks.len() > max_lines {
        result.push_str(&format!(
            "... {} more diff lines\n",
            hunks.len() - max_lines
        ));
    }
    Ok(result)
}

/// A private directory for Git's input files, removed when dropped.
struct WorkDirectory {
    path: PathBuf,
}

impl WorkDirectory {
    fn create(scratch: &Path) -> Result<Self> {
        let path = scratch.join(format!("text-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path })
    }

    fn write(&self, name: &str, content: &[u8]) -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.path.join(name))?;
        file.write_all(content)?;
        Ok(())
    }
}

impl Drop for WorkDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &[u8] =
        b"def area(r):\n    return 3.14 * r * r\n\ndef perimeter(r):\n    return 2 * 3.14 * r\n";

    #[test]
    fn edits_to_different_regions_merge_and_overlapping_edits_conflict() {
        let scratch = tempfile::tempdir().unwrap();
        let ours = String::from_utf8_lossy(BASE).replace("2 * 3.14", "2 * 3.14159");
        let theirs = String::from_utf8_lossy(BASE).replace("3.14 * r * r", "3.14159 * r * r");
        let merged = merge(scratch.path(), BASE, ours.as_bytes(), theirs.as_bytes()).unwrap();
        assert_eq!(
            merged,
            Merged::Clean(
                b"def area(r):\n    return 3.14159 * r * r\n\ndef perimeter(r):\n    return 2 * 3.14159 * r\n"
                    .to_vec()
            )
        );

        let other = String::from_utf8_lossy(BASE).replace("3.14 * r * r", "math.pi * r * r");
        let Merged::Conflict(regions) =
            merge(scratch.path(), BASE, other.as_bytes(), theirs.as_bytes()).unwrap()
        else {
            panic!("overlapping edits must conflict");
        };
        assert!(regions.starts_with(
            "after the line: def area(r):\n<<<<<<< yours\n    return math.pi * r * r\n"
        ));
        assert!(regions.ends_with("    return 3.14159 * r * r\n>>>>>>> incoming\n"));
        assert!(!regions.contains("perimeter"));
        assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_diff_names_its_versions_and_enclosing_definition_and_is_cut_at_the_limit() {
        let scratch = tempfile::tempdir().unwrap();
        let old =
            b"import math\n\n\ndef area(r):\n    scale = 1\n    unit = 1\n    offset = 0\n    return 3.14 * r * r * scale\n";
        let new =
            b"import math\n\n\ndef area(r):\n    scale = 1\n    unit = 1\n    offset = 0\n    return math.pi * r * r * scale\n";
        let text = diff(
            scratch.path(),
            old,
            new,
            "publication 7/lib.py",
            "publication 12/lib.py",
            80,
        )
        .unwrap();
        assert!(text.starts_with("--- publication 7/lib.py\n+++ publication 12/lib.py\n@@ "));
        assert!(text.contains("@@ def area(r):\n"));
        assert!(
            text.contains(
                "-    return 3.14 * r * r * scale\n+    return math.pi * r * r * scale\n"
            )
        );
        assert!(!text.contains("text-"));

        let cut = diff(scratch.path(), old, new, "a", "b", 2).unwrap();
        assert!(cut.ends_with(" more diff lines\n"));
        assert_eq!(diff(scratch.path(), old, old, "a", "b", 80).unwrap(), "");
        assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 0);
    }

    #[test]
    fn binary_invalid_and_oversized_content_is_not_text() {
        assert!(is_text(b"plain\n"));
        assert!(is_text(b""));
        assert!(!is_text(b"nul\0byte"));
        assert!(!is_text(&[0xff, 0xfe, 0xfd]));
        let scratch = tempfile::tempdir().unwrap();
        assert!(merge(scratch.path(), b"a\n", b"b\0", b"c\n").is_err());
        assert!(diff(scratch.path(), b"a\n", &[0xff], "a", "b", 80).is_err());
    }
}

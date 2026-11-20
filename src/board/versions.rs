//! SpecLM file versions.
//!
//! A version of a path is that path's entry in a publication. Its parent is
//! the publication its author held for the path when publishing, and a worker
//! holds a version once it has published or imported it. These records let an
//! import tell a file the worker never changed from one that both sides
//! changed, and find the common ancestor for a three-way merge.

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

use super::files::{FileVersion, Root};
use super::{Board, positive_id, select_files};
use crate::workspace::text::{self, MAX_TEXT_BYTES, Merged};

/// The most lines of conflicting regions returned for one file.
const CONFLICT_LINES: usize = 80;

/// How a worker's copy of a path relates to an incoming version of it.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Relation {
    /// The copy already equals the incoming version.
    Same,
    /// The copy is the starting project state, or a version the incoming one
    /// descends from. The incoming version replaces it.
    Behind,
    /// The copy descends from the incoming version and already includes it.
    Ahead,
    /// Both changed. `base` is their nearest common ancestor, or `None` when
    /// they share only the starting project state.
    Diverged { base: Option<i64> },
}

/// What the board can read of one version of a file.
pub(super) enum Content {
    Absent,
    Text(Vec<u8>),
    /// Binary, not UTF-8, or larger than the text limit.
    Opaque,
}

/// What an import does with one file.
enum Import {
    Unchanged,
    Write,
    Kept,
    Merged {
        object: String,
        version: FileVersion,
    },
    Conflict(String),
}

/// The publication whose version of `path` this worker holds.
pub(super) fn holding(db: &Connection, worker: usize, path: &str) -> Result<Option<i64>> {
    Ok(db
        .query_row(
            "SELECT publication FROM holdings WHERE worker=? AND path=?",
            params![worker, path],
            |row| row.get(0),
        )
        .optional()?)
}

pub(super) fn hold(db: &Connection, worker: usize, path: &str, publication: i64) -> Result<()> {
    db.execute(
        "INSERT INTO holdings(worker,path,publication) VALUES (?,?,?)
         ON CONFLICT(worker,path) DO UPDATE SET publication=excluded.publication",
        params![worker, path, publication],
    )?;
    Ok(())
}

/// Record a new publication's versions: each descends from the version its
/// author held, and the author now holds it.
pub(super) fn record_publication(
    db: &Connection,
    author: usize,
    publication: i64,
    body: &Value,
) -> Result<()> {
    for file in body["files"].as_array().context("invalid publication")? {
        let path = file["path"].as_str().context("invalid publication path")?;
        if let Some(parent) = holding(db, author, path)? {
            db.execute(
                "INSERT INTO version_parents(publication,path,parent) VALUES (?,?,?)",
                params![publication, path, parent],
            )?;
        }
        hold(db, author, path, publication)?;
    }
    Ok(())
}

/// A publication's version of a path: `None` when the publication does not
/// include the path, `Some(None)` when it deletes the path.
pub(super) fn version(
    db: &Connection,
    publication: i64,
    path: &str,
) -> Result<Option<Option<FileVersion>>> {
    let encoded: Option<String> = db
        .query_row(
            "SELECT version FROM publication_files WHERE publication=? AND path=?",
            params![publication, path],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match encoded {
        Some(text) => Some(serde_json::from_str(&text)?),
        None => None,
    })
}

/// The publication and the versions it descends from, newest first.
fn ancestors(db: &Connection, publication: i64, path: &str) -> Result<Vec<i64>> {
    let mut chain = vec![publication];
    let mut current = publication;
    while let Some(parent) = db
        .query_row(
            "SELECT parent FROM version_parents WHERE publication=? AND path=?",
            params![current, path],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    {
        // A parent is always an earlier publication; never follow a cycle.
        if chain.contains(&parent) {
            break;
        }
        chain.push(parent);
        current = parent;
    }
    Ok(chain)
}

/// Whether the version `incoming` adds nothing to the version `reference`:
/// `reference` descends from it or has its content, or `incoming` still has
/// the content of their common ancestor and so changed nothing since the two
/// diverged. A version that restores older content after `reference` is new.
pub(super) fn includes(
    db: &Connection,
    reference: i64,
    path: &str,
    incoming: i64,
    target: &Option<FileVersion>,
) -> Result<bool> {
    let mine = ancestors(db, reference, path)?;
    if mine.contains(&incoming) || version(db, reference, path)?.as_ref() == Some(target) {
        return Ok(true);
    }
    let lineage = ancestors(db, incoming, path)?;
    match mine.into_iter().find(|ancestor| lineage.contains(ancestor)) {
        Some(common) => Ok(version(db, common, path)?.as_ref() == Some(target)),
        None => Ok(false),
    }
}

/// The newest publication whose version of `path` has this content.
fn published_as(db: &Connection, path: &str, content: &Option<FileVersion>) -> Result<Option<i64>> {
    // Canonical struct serialization matches what publishing stored.
    Ok(db.query_row(
        "SELECT MAX(publication) FROM publication_files WHERE path=? AND version=?",
        params![path, serde_json::to_string(content)?],
        |row| row.get(0),
    )?)
}

pub(super) fn relation(
    db: &Connection,
    worker: usize,
    path: &str,
    incoming: i64,
    target: &Option<FileVersion>,
    local: &Option<FileVersion>,
    baseline: &Option<FileVersion>,
) -> Result<Relation> {
    if local == target {
        return Ok(Relation::Same);
    }
    let held = holding(db, worker, path)?;
    // A file the worker never published or imported, still as the project
    // started, has no changes of its own.
    if held.is_none() && local == baseline {
        return Ok(Relation::Behind);
    }
    // The copy's own version: the worker's holding when the content still
    // matches it, otherwise any publication with the same content.
    let known = match held {
        Some(held) if version(db, held, path)?.as_ref() == Some(local) => Some(held),
        _ => published_as(db, path, local)?,
    };
    let lineage = ancestors(db, incoming, path)?;
    if known.is_some_and(|known| lineage.contains(&known)) {
        return Ok(Relation::Behind);
    }
    // An edited copy still descends from the version the worker holds.
    let Some(reference) = known.or(held) else {
        return Ok(Relation::Diverged { base: None });
    };
    if includes(db, reference, path, incoming, target)? {
        return Ok(Relation::Ahead);
    }
    let base = ancestors(db, reference, path)?
        .into_iter()
        .find(|ancestor| lineage.contains(ancestor));
    Ok(Relation::Diverged { base })
}

/// The content of `name` under `root` at an observed version.
pub(super) fn content(root: &Root, name: &str, version: &Option<FileVersion>) -> Result<Content> {
    let Some(version) = version else {
        return Ok(Content::Absent);
    };
    if version.bytes > MAX_TEXT_BYTES {
        return Ok(Content::Opaque);
    }
    let bytes = root.read(name, version, MAX_TEXT_BYTES)?;
    Ok(if text::is_text(&bytes) {
        Content::Text(bytes)
    } else {
        Content::Opaque
    })
}

/// The executable bits of a merged file: the side that changed them wins, and
/// the worker's own bits are kept when both sides did.
fn merged_executable(base: Option<&FileVersion>, ours: &FileVersion, theirs: &FileVersion) -> u32 {
    let base = base.map_or(theirs.executable, |version| version.executable);
    if ours.executable != base {
        ours.executable
    } else {
        theirs.executable
    }
}

/// Keep at most `limit` lines and say how many were left out.
fn first_lines(text: &str, limit: usize) -> String {
    let total = text.lines().count();
    if total <= limit {
        return text.to_owned();
    }
    let mut kept: String = text
        .lines()
        .take(limit)
        .flat_map(|line| [line, "\n"])
        .collect();
    kept.push_str(&format!("... {} more conflict lines\n", total - limit));
    kept
}

impl Board {
    /// The content of a publication's version of `path`.
    pub(super) fn published_content(&self, publication: i64, path: &str) -> Result<Content> {
        let manifest = self.publication(publication)?;
        let file = manifest["files"]
            .as_array()
            .and_then(|files| files.iter().find(|file| file["path"] == path))
            .with_context(|| format!("{path} is not in publication {publication}"))?;
        let version: Option<FileVersion> = serde_json::from_value(file["result"].clone())?;
        match file["object"].as_str() {
            Some(object) => content(&self.objects, object, &version),
            None => Ok(Content::Absent),
        }
    }

    /// Import a publication file by file. A file the worker did not change is
    /// replaced, the worker's own edits are merged with the incoming version
    /// against their common ancestor, and a file whose edits overlap stays
    /// unchanged. Written and merged files are installed even when another
    /// file conflicts.
    pub(super) fn apply_merging(
        &mut self,
        worker: usize,
        key: &str,
        digest: &str,
        args: &Value,
    ) -> Result<Value> {
        let id = positive_id(args, "publication_id")?;
        let publication = self.publication(id)?;
        let selected = select_files(&publication, args)?;
        ensure!(!selected.is_empty(), "publication has no selected files");
        let mut decisions = serde_json::Map::new();
        let mut conflicts = serde_json::Map::new();
        let mut installs = Vec::new();
        let mut held = Vec::new();
        for file in &selected {
            let path = file["path"].as_str().context("invalid publication path")?;
            self.require_access(worker, path, true)?;
            let local = self.workers[worker - 1].version(path)?;
            let target: Option<FileVersion> = serde_json::from_value(file["result"].clone())?;
            if let Some(object) = file["object"].as_str() {
                self.objects
                    .verify_object(object, target.as_ref().context("missing object manifest")?)?;
            }
            let decision = match self.import(worker, id, path, &target, &local)? {
                Import::Unchanged => {
                    held.push(path);
                    "unchanged"
                }
                Import::Write => {
                    installs.push(json!({"path": path, "result": target, "object": file["object"], "before": local}));
                    held.push(path);
                    "write"
                }
                Import::Kept => "kept",
                Import::Merged { object, version } => {
                    installs.push(
                        json!({"path": path, "result": version, "object": object, "before": local}),
                    );
                    held.push(path);
                    "merged"
                }
                Import::Conflict(detail) => {
                    conflicts.insert(path.to_owned(), json!(detail));
                    "conflict"
                }
            };
            decisions.insert(path.to_owned(), json!(decision));
        }
        let detail = json!({"publication_id": id, "files": installs, "held": held,
            "decisions": decisions, "conflicts": conflicts});
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("INSERT INTO requests(worker,key,name,digest,state,detail) VALUES (?,?,'delm_apply',?,'applying',?)",
            params![worker, key, digest, serde_json::to_string(&detail)?])?;
        tx.commit()?;
        for file in detail["files"].as_array().unwrap() {
            let path = file["path"].as_str().unwrap();
            let expected: Option<FileVersion> = serde_json::from_value(file["result"].clone())?;
            let before: Option<FileVersion> = serde_json::from_value(file["before"].clone())?;
            self.workers[worker - 1].install(path, &self.objects, file["object"].as_str(), expected.as_ref(), before.as_ref())
                .with_context(|| format!("import outcome is unknown at {path}; inspect the worker tree and retry the same idempotency key to reconcile"))?;
        }
        self.reconcile_apply(worker, key, &serde_json::to_string(&detail)?)
    }

    fn import(
        &self,
        worker: usize,
        publication: i64,
        path: &str,
        target: &Option<FileVersion>,
        local: &Option<FileVersion>,
    ) -> Result<Import> {
        let baseline = self.baseline.version(path)?;
        let base = match relation(
            &self.db,
            worker,
            path,
            publication,
            target,
            local,
            &baseline,
        )? {
            Relation::Same => return Ok(Import::Unchanged),
            Relation::Behind => return Ok(Import::Write),
            Relation::Ahead => return Ok(Import::Kept),
            Relation::Diverged { base } => base,
        };
        let ours = content(&self.workers[worker - 1], path, local)?;
        let theirs = self.published_content(publication, path)?;
        let (ours, theirs) = match (ours, theirs) {
            (Content::Text(ours), Content::Text(theirs)) => (ours, theirs),
            (_, Content::Absent) => {
                return Ok(Import::Conflict(format!(
                    "{path}: the incoming version deletes this file and your copy has changes"
                )));
            }
            (Content::Absent, _) => {
                return Ok(Import::Conflict(format!(
                    "{path}: you deleted this file and the incoming version changes it"
                )));
            }
            _ => {
                return Ok(Import::Conflict(format!(
                    "{path}: your copy and the incoming version both changed, and the file is not mergeable text"
                )));
            }
        };
        let (base, base_version) = match base {
            Some(ancestor) => (
                self.published_content(ancestor, path)?,
                version(&self.db, ancestor, path)?.flatten(),
            ),
            None => (content(&self.baseline, path, &baseline)?, baseline),
        };
        let base = match base {
            Content::Text(base) => base,
            Content::Absent => Vec::new(),
            Content::Opaque => {
                return Ok(Import::Conflict(format!(
                    "{path}: your copy and the incoming version both changed, and their common ancestor is not mergeable text"
                )));
            }
        };
        match text::merge(&self.scratch, &base, &ours, &theirs)? {
            Merged::Clean(merged) => {
                let object = uuid::Uuid::new_v4().to_string();
                let executable = match (local, target) {
                    (Some(ours), Some(theirs)) => {
                        merged_executable(base_version.as_ref(), ours, theirs)
                    }
                    _ => 0,
                };
                let version = self.objects.store(&object, &merged, executable)?;
                Ok(Import::Merged { object, version })
            }
            Merged::Conflict(regions) => Ok(Import::Conflict(format!(
                "{path}: your changes and the incoming changes overlap\n{}",
                first_lines(&regions, CONFLICT_LINES)
            ))),
        }
    }
}

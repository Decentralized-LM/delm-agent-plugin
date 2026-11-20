//! SpecLM board messages.
//!
//! The board tells a worker what changed without waiting to be asked: a new
//! task, a failure its peer reported, files its peer published that it has
//! not imported, or a new version of a file it holds. A message is queued
//! when the change is recorded and rendered when it is delivered, against the
//! versions the worker holds at that moment, so a message with nothing new is
//! dropped. The host delivers the rendered text after one of the worker's
//! tool calls.

use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use super::files::FileVersion;
use super::versions::{self, Content};
use super::{Board, compact};
use crate::workspace::text;

/// The most lines shown for one file's diff.
const DIFF_LINES: usize = 80;
/// A diff with more bytes than this is described instead of shown.
const DIFF_BYTES: usize = 32 * 1024;
/// The most lines in one delivery. Later messages are listed by their first line.
const DELIVERY_LINES: usize = 400;
/// The most files named in one list. The rest are counted.
const LISTED_PATHS: usize = 8;

const TASK: &str = "task";
const PUBLICATION: &str = "publication";
const FAILURE: &str = "failure";

/// Board messages rendered for one worker. The host hands `text` to the
/// worker and then records the delivery with [`Board::mark_delivered`].
#[derive(Debug)]
pub struct Delivery {
    pub text: String,
    worker: usize,
    messages: Vec<i64>,
}

fn peer(worker: usize) -> usize {
    3 - worker
}

fn queue(db: &Connection, recipient: usize, kind: &str, subject: i64) -> Result<()> {
    db.execute(
        "INSERT INTO messages(recipient,kind,subject) VALUES (?,?,?)",
        params![recipient, kind, subject],
    )?;
    Ok(())
}

/// Tell the peer about a task its author just created.
pub(super) fn queue_task(db: &Connection, author: usize, task: i64) -> Result<()> {
    queue(db, peer(author), TASK, task)
}

/// Tell the peer about a publication that reports a failure or has files.
/// Whether its files are news to the peer is decided when the message is
/// rendered.
pub(super) fn queue_publication(
    db: &Connection,
    author: usize,
    publication: i64,
    body: &Value,
) -> Result<()> {
    let recipient = peer(author);
    if body["failure"]
        .as_str()
        .is_some_and(|text| !text.is_empty())
    {
        return queue(db, recipient, FAILURE, publication);
    }
    if body["files"]
        .as_array()
        .context("invalid publication")?
        .is_empty()
    {
        return Ok(());
    }
    queue(db, recipient, PUBLICATION, publication)
}

/// Tell a worker that just took hold of a version when its peer has already
/// published a newer one of the same file.
pub(super) fn queue_newer_version(
    db: &Connection,
    worker: usize,
    path: &str,
    held: i64,
) -> Result<()> {
    let newer: Option<i64> = db.query_row(
        "SELECT MAX(files.publication) FROM publication_files files
         JOIN publications ON publications.id=files.publication
         WHERE files.path=? AND files.publication>? AND publications.worker!=?",
        params![path, held, worker],
        |row| row.get(0),
    )?;
    let Some(newer) = newer else {
        return Ok(());
    };
    let Some(target) = versions::version(db, newer, path)? else {
        return Ok(());
    };
    if versions::includes(db, held, path, newer, &target)? {
        return Ok(());
    }
    let queued: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE recipient=? AND kind=? AND subject=? AND delivered=0)",
        params![worker, PUBLICATION, newer],
        |row| row.get(0),
    )?;
    if !queued {
        queue(db, worker, PUBLICATION, newer)?;
    }
    Ok(())
}

/// What a worker is told when a message cannot be rendered.
fn unrendered(kind: &str, subject: i64) -> String {
    match kind {
        TASK => format!("New task with task_id {subject}. Read the board for its details."),
        _ => format!(
            "Your peer published publication {subject}. Its details could not be shown here; inspect it with delm_expand(publication_id={subject})."
        ),
    }
}

impl Board {
    /// The worker's undelivered board messages as one text, or `None` when
    /// nothing is new to it. Messages that no longer say anything new are
    /// recorded as delivered here.
    pub fn pending_messages(&mut self, worker: usize) -> Result<Option<Delivery>> {
        ensure!((1..=2).contains(&worker), "unbound worker identity");
        self.locked(|board| {
            let queued: Vec<(i64, String, i64)> = {
                let mut query = board.db.prepare(
                    "SELECT id,kind,subject FROM messages WHERE recipient=? AND delivered=0 ORDER BY id",
                )?;
                query
                    .query_map([worker], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                    .collect::<std::result::Result<_, _>>()?
            };
            if queued.is_empty() {
                return Ok(None);
            }
            let mut shown = Vec::new();
            for (_, kind, subject) in &queued {
                match board.render(worker, kind, *subject) {
                    Ok(Some(text)) => shown.push(text),
                    Ok(None) => {}
                    // One message that cannot be rendered must not hold back the rest.
                    Err(_) => shown.push(unrendered(kind, *subject)),
                }
            }
            let delivery = Delivery {
                text: assemble(worker, &shown),
                worker,
                messages: queued.into_iter().map(|(id, _, _)| id).collect(),
            };
            if shown.is_empty() {
                board.record_delivery(&delivery)?;
                return Ok(None);
            }
            Ok(Some(delivery))
        })
    }

    /// Record that the host handed `delivery` to its worker.
    pub fn mark_delivered(&mut self, delivery: &Delivery) -> Result<()> {
        self.locked(|board| board.record_delivery(delivery))
    }

    fn record_delivery(&mut self, delivery: &Delivery) -> Result<()> {
        let tx = self.db.transaction()?;
        for id in &delivery.messages {
            tx.execute(
                "UPDATE messages SET delivered=1 WHERE id=? AND recipient=?",
                params![id, delivery.worker],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Hold the board's cross-process lock for one operation.
    fn locked<T>(&mut self, operation: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.lock.lock_exclusive()?;
        let result = operation(self);
        let unlocked = FileExt::unlock(&self.lock);
        if result.is_ok() {
            unlocked?;
        }
        result
    }

    /// One message as text, or `None` when it has nothing new for `worker`.
    fn render(&self, worker: usize, kind: &str, subject: i64) -> Result<Option<String>> {
        match kind {
            TASK => self.render_task(worker, subject),
            PUBLICATION | FAILURE => self.render_publication(worker, subject, kind == FAILURE),
            _ => Ok(None),
        }
    }

    fn render_task(&self, worker: usize, task: i64) -> Result<Option<String>> {
        let row: Option<(Option<usize>, String, String, u64)> = self
            .db
            .query_row(
                "SELECT owner,state,body,(SELECT COUNT(*) FROM tasks earlier WHERE earlier.id<=tasks.id)
                 FROM tasks WHERE id=?",
                [task],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((owner, state, body, number)) = row else {
            return Ok(None);
        };
        // The worker already knows a task it has taken.
        if owner == Some(worker) {
            return Ok(None);
        }
        let body: Value = serde_json::from_str(&body)?;
        let state = match owner {
            Some(owner) if state == "claimed" => format!("claimed by worker {owner}"),
            _ => state,
        };
        Ok(Some(format!(
            "New task #{number} \"{}\" ({state}, task_id {task}): {}",
            body["title"].as_str().unwrap_or(""),
            compact(&body["description"], 256)
        )))
    }

    fn render_publication(&self, worker: usize, id: i64, failure: bool) -> Result<Option<String>> {
        let publication = self.publication(id)?;
        let author = publication["worker"].as_u64().unwrap_or(0);
        let files = publication["files"]
            .as_array()
            .context("invalid publication")?;
        let (paths, changes) = self.held_changes(worker, id, files)?;
        let import = format!("Import it with delm_apply(publication_id={id}).");
        let mut text = if failure {
            let mut text = format!(
                "Worker {author} reported a failure: {}",
                compact(&publication["failure"], 2048)
            );
            if !files.is_empty() {
                text.push_str(&format!(
                    "\nA fix is attached as publication {id}. {import}"
                ));
            }
            text
        } else {
            let unimported = self.unimported(worker, files)?;
            if paths.is_empty() && unimported.is_empty() {
                return Ok(None);
            }
            let unfinished = compact(&publication["unfinished"], 256);
            let draft = if unfinished.is_empty() {
                ""
            } else {
                " [draft]"
            };
            let mut text = if paths.is_empty() {
                format!(
                    "Worker {author} published {}{draft}, publication {id}.",
                    listed(&unimported)
                )
            } else {
                let mut text = format!(
                    "Worker {author} published a new version of {}{draft}, publication {id}.",
                    paths.join(", ")
                );
                if !unimported.is_empty() {
                    text.push_str(&format!(
                        " It also has files you have not imported: {}.",
                        listed(&unimported)
                    ));
                }
                text
            };
            text.push_str(&format!(" {import}"));
            if !unfinished.is_empty() {
                text.push_str(&format!(" Unfinished: {unfinished}"));
            }
            text
        };
        for change in changes {
            text.push('\n');
            text.push_str(change.trim_end_matches('\n'));
        }
        Ok(Some(text))
    }

    /// For each file of a publication that `worker` holds at another version
    /// and has not already included: its path, and the change from the held
    /// version as text.
    fn held_changes(
        &self,
        worker: usize,
        publication: i64,
        files: &[Value],
    ) -> Result<(Vec<String>, Vec<String>)> {
        let mut paths = Vec::new();
        let mut changes = Vec::new();
        for file in files {
            let path = file["path"].as_str().context("invalid publication path")?;
            let target: Option<FileVersion> = serde_json::from_value(file["result"].clone())?;
            let Some(held) = versions::holding(&self.db, worker, path)? else {
                continue;
            };
            if versions::includes(&self.db, held, path, publication, &target)? {
                continue;
            }
            paths.push(path.to_owned());
            changes.push(self.change(worker, path, held, publication)?);
        }
        Ok((paths, changes))
    }

    /// The files of a publication that `worker` has not imported in any
    /// version and that differ from the starting project, whose version the
    /// publication recorded as `base`. A deleted file is marked.
    fn unimported(&self, worker: usize, files: &[Value]) -> Result<Vec<String>> {
        let mut paths = Vec::new();
        for file in files {
            let path = file["path"].as_str().context("invalid publication path")?;
            if versions::holding(&self.db, worker, path)?.is_some() {
                continue;
            }
            let published: Option<FileVersion> = serde_json::from_value(file["result"].clone())?;
            let starting: Option<FileVersion> = serde_json::from_value(file["base"].clone())?;
            if published == starting {
                continue;
            }
            paths.push(match published {
                Some(_) => path.to_owned(),
                None => format!("{path} (deleted)"),
            });
        }
        Ok(paths)
    }

    fn change(&self, worker: usize, path: &str, held: i64, publication: i64) -> Result<String> {
        let from = format!("the version you hold (publication {held})");
        // The diff shows file content, so it follows the worker's read permission.
        if self.require_access(worker, path, false).is_err() {
            return Ok(format!(
                "{path}: changed from {from}; your file permissions do not allow showing it"
            ));
        }
        let old = self.published_content(held, path)?;
        let new = self.published_content(publication, path)?;
        let (old, new) = match (old, new) {
            (_, Content::Absent) => return Ok(format!("{path}: deleted; {from} still has it")),
            (Content::Opaque, _) | (_, Content::Opaque) => {
                return Ok(format!(
                    "{path}: changed from {from}; it is not text, so no diff is shown"
                ));
            }
            (Content::Absent, Content::Text(new)) => (Vec::new(), new),
            (Content::Text(old), Content::Text(new)) => (old, new),
        };
        let diff = text::diff(
            &self.scratch,
            &old,
            &new,
            &format!("publication {held}/{path}"),
            &format!("publication {publication}/{path}"),
            DIFF_LINES,
        )?;
        if diff.is_empty() {
            return Ok(format!("{path}: same content as {from}"));
        }
        if diff.len() > DIFF_BYTES {
            return Ok(format!(
                "{path}: changed from {from}; the diff is large, inspect it with delm_expand(publication_id={publication})"
            ));
        }
        Ok(format!("{path}: diff from {from}\n{diff}"))
    }
}

/// The first `LISTED_PATHS` paths, then how many more there are.
fn listed(paths: &[String]) -> String {
    let mut text = paths
        .iter()
        .take(LISTED_PATHS)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if paths.len() > LISTED_PATHS {
        text.push_str(&format!(" and {} more", paths.len() - LISTED_PATHS));
    }
    text
}

/// Number the messages under one heading. Once the delivery is full, later
/// messages are listed by their first line only.
fn assemble(worker: usize, shown: &[String]) -> String {
    let mut text = format!("DeLM board messages for worker {worker} ({}):", shown.len());
    let mut used = 0;
    for (index, message) in shown.iter().enumerate() {
        let lines = message.lines().count();
        text.push_str(&format!("\n{}. ", index + 1));
        if used + lines > DELIVERY_LINES && index > 0 {
            text.push_str(message.lines().next().unwrap_or(""));
            text.push_str(" (details omitted: this delivery is full; inspect with delm_expand)");
        } else {
            text.push_str(message);
            used += lines;
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_delivery_lists_later_messages_by_their_first_line() {
        let long = |name: &str| {
            let mut text = format!("{name} changed");
            for line in 0..(DELIVERY_LINES / 2 - 1) {
                text.push_str(&format!("\n+line {line}"));
            }
            text
        };
        let text = assemble(1, &[long("a.py"), long("b.py"), long("c.py")]);
        assert!(
            text.starts_with("DeLM board messages for worker 1 (3):\n1. a.py changed\n+line 0\n")
        );
        assert!(text.contains("\n2. b.py changed\n+line 0\n"));
        assert!(text.ends_with(
            "\n3. c.py changed (details omitted: this delivery is full; inspect with delm_expand)"
        ));
        // A single message is always shown, whatever its length.
        let alone = assemble(2, &[long("a.py") + &long("more")]);
        assert!(alone.ends_with(&format!("+line {}", DELIVERY_LINES / 2 - 2)));
    }
}

//! SpecLM board behavior: file versions, merging imports, and board messages.

use super::tests::{Fixture, publish};
use super::*;
use std::os::unix::fs::PermissionsExt;

const BASE: &str =
    "def area(r):\n    return 3.14 * r * r\n\n\ndef perimeter(r):\n    return 2 * 3.14 * r\n";

fn speclm() -> (Fixture, Board) {
    let fixture = Fixture::new();
    fixture.seed("lib.py", BASE.as_bytes());
    let board = fixture.board_in(Mode::SpecLm);
    (fixture, board)
}

fn write(fixture: &Fixture, worker: usize, name: &str, text: &str) {
    fs::write(fixture.workers[worker - 1].join(name), text).unwrap();
}

fn read(fixture: &Fixture, worker: usize, name: &str) -> String {
    fs::read_to_string(fixture.workers[worker - 1].join(name)).unwrap()
}

fn apply(board: &mut Board, worker: usize, key: &str, publication: i64) -> Value {
    board
        .call(
            worker,
            "delm_apply",
            json!({"idempotency_key":key,"publication_id":publication}),
        )
        .unwrap()["result"]
        .clone()
}

fn rows(board: &Board, table: &str) -> i64 {
    board
        .db
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

fn messages(board: &mut Board, worker: usize) -> Option<String> {
    let delivery = board.pending_messages(worker).unwrap()?;
    board.mark_delivered(&delivery).unwrap();
    Some(delivery.text)
}

#[test]
fn publishing_records_each_version_its_parent_and_who_holds_it() {
    let (fixture, mut board) = speclm();
    write(
        &fixture,
        1,
        "lib.py",
        &BASE.replace("3.14 * r * r", "3.1416 * r * r"),
    );
    let first = publish(&mut board, 1, "first", &["lib.py"]);
    assert_eq!(
        versions::holding(&board.db, 1, "lib.py").unwrap(),
        Some(first)
    );
    assert_eq!(versions::holding(&board.db, 2, "lib.py").unwrap(), None);
    assert_eq!(rows(&board, "version_parents"), 0);

    write(
        &fixture,
        1,
        "lib.py",
        &BASE.replace("3.14 * r * r", "math.pi * r * r"),
    );
    let second = publish(&mut board, 1, "second", &["lib.py"]);
    assert_eq!(
        versions::holding(&board.db, 1, "lib.py").unwrap(),
        Some(second)
    );
    let parent: i64 = board
        .db
        .query_row(
            "SELECT parent FROM version_parents WHERE publication=? AND path='lib.py'",
            [second],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(parent, first);
}

#[test]
fn a_classic_board_records_no_versions_holdings_or_messages() {
    let fixture = Fixture::new();
    fixture.seed("lib.py", BASE.as_bytes());
    let mut board = fixture.board();
    write(&fixture, 1, "lib.py", "changed\n");
    let id = publish(&mut board, 1, "publish", &["lib.py"]);
    board
        .call(
            1,
            "delm_task_create",
            json!({"idempotency_key":"task","title":"Parser","description":"Write the parser"}),
        )
        .unwrap();
    let result = apply(&mut board, 2, "import", id);
    assert_eq!(
        result,
        json!({"publication_id":id,"paths":["lib.py"],"confirmed":true})
    );
    for table in ["version_parents", "holdings", "messages"] {
        assert_eq!(rows(&board, table), 0, "{table}");
    }
    assert!(board.pending_messages(2).unwrap().is_none());
}

#[test]
fn an_unchanged_copy_is_replaced_and_a_newer_copy_is_kept() {
    let (fixture, mut board) = speclm();
    let draft = BASE.replace("3.14 * r * r", "3.1416 * r * r");
    write(&fixture, 1, "lib.py", &draft);
    let first = publish(&mut board, 1, "first", &["lib.py"]);
    let result = apply(&mut board, 2, "import-first", first);
    assert_eq!(result["decisions"], json!({"lib.py":"write"}));
    assert_eq!(result["paths"], json!(["lib.py"]));
    assert_eq!(result["confirmed"], true);
    assert_eq!(read(&fixture, 2, "lib.py"), draft);
    assert_eq!(
        versions::holding(&board.db, 2, "lib.py").unwrap(),
        Some(first)
    );

    // The holder's copy is an ancestor of the next version: replaced again.
    let revised = BASE.replace("3.14 * r * r", "math.pi * r * r");
    write(&fixture, 1, "lib.py", &revised);
    let second = publish(&mut board, 1, "second", &["lib.py"]);
    assert_eq!(
        apply(&mut board, 2, "import-second", second)["decisions"],
        json!({"lib.py":"write"})
    );
    assert_eq!(read(&fixture, 2, "lib.py"), revised);

    // An older version never replaces a copy that descends from it.
    let stale = apply(&mut board, 2, "import-stale", first);
    assert_eq!(stale["decisions"], json!({"lib.py":"kept"}));
    assert_eq!(stale["paths"], json!([]));
    assert_eq!(stale["confirmed"], true);
    assert_eq!(read(&fixture, 2, "lib.py"), revised);
    assert_eq!(
        versions::holding(&board.db, 2, "lib.py").unwrap(),
        Some(second)
    );
    assert_eq!(
        apply(&mut board, 2, "import-same", second)["decisions"],
        json!({"lib.py":"unchanged"})
    );
}

#[test]
fn local_edits_merge_with_a_new_version_and_overlapping_edits_conflict() {
    let (fixture, mut board) = speclm();
    write(
        &fixture,
        1,
        "lib.py",
        &BASE.replace("3.14 * r * r", "3.1416 * r * r"),
    );
    let first = publish(&mut board, 1, "first", &["lib.py"]);
    apply(&mut board, 2, "import-first", first);

    // The consumer builds on the draft while the producer revises it.
    let building = read(&fixture, 2, "lib.py").replace("2 * 3.14 * r", "2 * 3.1416 * r");
    write(&fixture, 2, "lib.py", &building);
    write(
        &fixture,
        1,
        "lib.py",
        &BASE.replace("3.14 * r * r", "math.pi * r * r"),
    );
    let second = publish(&mut board, 1, "second", &["lib.py"]);
    let merged = apply(&mut board, 2, "import-second", second);
    assert_eq!(merged["decisions"], json!({"lib.py":"merged"}));
    assert_eq!(merged["conflicts"], json!({}));
    assert_eq!(
        read(&fixture, 2, "lib.py"),
        "def area(r):\n    return math.pi * r * r\n\n\ndef perimeter(r):\n    return 2 * 3.1416 * r\n"
    );
    assert_eq!(
        versions::holding(&board.db, 2, "lib.py").unwrap(),
        Some(second)
    );

    // Both sides now change the same line. The consumer's file is left alone,
    // and the other file in the publication is still imported.
    let mine = read(&fixture, 2, "lib.py").replace("math.pi * r * r", "math.pi * r ** 2");
    write(&fixture, 2, "lib.py", &mine);
    write(
        &fixture,
        1,
        "lib.py",
        &BASE.replace("3.14 * r * r", "math.tau / 2 * r * r"),
    );
    write(&fixture, 1, "notes.txt", "area uses tau\n");
    let third = publish(&mut board, 1, "third", &["lib.py", "notes.txt"]);
    let conflicted = apply(&mut board, 2, "import-third", third);
    assert_eq!(
        conflicted["decisions"],
        json!({"lib.py":"conflict","notes.txt":"write"})
    );
    assert_eq!(conflicted["paths"], json!(["notes.txt"]));
    assert_eq!(conflicted["confirmed"], false);
    let regions = conflicted["conflicts"]["lib.py"].as_str().unwrap();
    assert!(
        regions
            .starts_with("lib.py: your changes and the incoming changes overlap\nafter the line: def area(r):\n<<<<<<< yours\n")
    );
    assert!(regions.contains("    return math.pi * r ** 2\n"));
    assert!(regions.contains("    return math.tau / 2 * r * r\n>>>>>>> incoming\n"));
    assert_eq!(read(&fixture, 2, "lib.py"), mine);
    assert_eq!(read(&fixture, 2, "notes.txt"), "area uses tau\n");
    assert_eq!(
        versions::holding(&board.db, 2, "lib.py").unwrap(),
        Some(second)
    );

    // The same request replays its recorded answer without importing again.
    assert_eq!(apply(&mut board, 2, "import-third", third), conflicted);
}

#[test]
fn edits_that_were_never_published_merge_against_the_starting_project() {
    let (fixture, mut board) = speclm();
    write(
        &fixture,
        1,
        "lib.py",
        &BASE.replace("3.14 * r * r", "math.pi * r * r"),
    );
    let id = publish(&mut board, 1, "publish", &["lib.py"]);
    write(
        &fixture,
        2,
        "lib.py",
        &BASE.replace("2 * 3.14 * r", "math.tau * r"),
    );
    let result = apply(&mut board, 2, "import", id);
    assert_eq!(result["decisions"], json!({"lib.py":"merged"}));
    assert_eq!(
        read(&fixture, 2, "lib.py"),
        "def area(r):\n    return math.pi * r * r\n\n\ndef perimeter(r):\n    return math.tau * r\n"
    );
}

#[test]
fn deletions_and_files_that_are_not_text_are_replaced_or_refused_but_never_merged() {
    let (fixture, mut board) = speclm();
    fixture.seed("asset.bin", &[0, 1, 2, 3]);
    fixture.seed("old.txt", b"remove me\n");
    fixture.seed("notes.txt", b"first\n");
    fs::write(fixture.workers[0].join("asset.bin"), [0, 9, 9, 9]).unwrap();
    fs::remove_file(fixture.workers[0].join("old.txt")).unwrap();
    write(&fixture, 1, "notes.txt", "second\n");
    let id = publish(
        &mut board,
        1,
        "publish",
        &["asset.bin", "old.txt", "notes.txt"],
    );

    // Untouched copies follow the publication, including its deletion.
    let clean = apply(&mut board, 2, "import", id);
    assert_eq!(
        clean["decisions"],
        json!({"asset.bin":"write","old.txt":"write","notes.txt":"write"})
    );
    assert!(!fixture.workers[1].join("old.txt").exists());
    assert_eq!(
        fs::read(fixture.workers[1].join("asset.bin")).unwrap(),
        [0, 9, 9, 9]
    );

    // A local change cannot be merged with a binary change or with a deletion.
    fs::write(fixture.workers[1].join("asset.bin"), [7, 7]).unwrap();
    write(&fixture, 2, "notes.txt", "second, with my note\n");
    fs::write(fixture.workers[0].join("asset.bin"), [0, 5, 5, 5]).unwrap();
    fs::remove_file(fixture.workers[0].join("notes.txt")).unwrap();
    let next = publish(&mut board, 1, "next", &["asset.bin", "notes.txt"]);
    let refused = apply(&mut board, 2, "import-next", next);
    assert_eq!(
        refused["decisions"],
        json!({"asset.bin":"conflict","notes.txt":"conflict"})
    );
    assert!(
        refused["conflicts"]["asset.bin"]
            .as_str()
            .unwrap()
            .contains("not mergeable text")
    );
    assert!(
        refused["conflicts"]["notes.txt"]
            .as_str()
            .unwrap()
            .contains("deletes this file")
    );
    assert_eq!(refused["confirmed"], false);
    assert_eq!(refused["paths"], json!([]));
    assert_eq!(
        fs::read(fixture.workers[1].join("asset.bin")).unwrap(),
        [7, 7]
    );
    assert_eq!(read(&fixture, 2, "notes.txt"), "second, with my note\n");
    assert_eq!(
        versions::holding(&board.db, 2, "notes.txt").unwrap(),
        Some(id)
    );
}

#[test]
fn the_peer_is_told_about_new_tasks_once_and_not_about_tasks_it_took() {
    let (_fixture, mut board) = speclm();
    let task = |board: &mut Board, key: &str, title: &str| {
        board
            .call(1, "delm_task_create", json!({"idempotency_key":key,"title":title,"description":format!("Implement the {title}")}))
            .unwrap()["result"]["task_id"]
            .as_i64()
            .unwrap()
    };
    let parser = task(&mut board, "parser", "parser");
    let printer = task(&mut board, "printer", "printer");
    board
        .call(
            2,
            "delm_task_claim",
            json!({"idempotency_key":"claim","task_id":parser}),
        )
        .unwrap();
    board
        .call(
            1,
            "delm_task_claim",
            json!({"idempotency_key":"own","task_id":printer}),
        )
        .unwrap();

    // Rendering does not record delivery; the host does after handing it over.
    let pending = board.pending_messages(2).unwrap().unwrap();
    assert_eq!(
        board.pending_messages(2).unwrap().unwrap().text,
        pending.text
    );
    assert_eq!(
        pending.text,
        format!(
            "DeLM board messages for worker 2 (1):\n1. New task #2 \"printer\" (claimed by worker 1, task_id {printer}): Implement the printer"
        )
    );
    board.mark_delivered(&pending).unwrap();
    assert!(board.pending_messages(2).unwrap().is_none());
    assert!(board.pending_messages(1).unwrap().is_none());

    // A split tells the peer about each task it exposes.
    let version = board.view().unwrap()["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["task_id"] == printer)
        .unwrap()["version"]
        .as_i64()
        .unwrap();
    board
        .call(
            1,
            "delm_task_split",
            json!({"idempotency_key":"split","task_id":printer,"expected_version":version,
            "remaining":{"title":"printer core","description":"Keep the core"},
            "tasks":[{"title":"printer colors","description":"Add color output"}]}),
        )
        .unwrap();
    let text = messages(&mut board, 2).unwrap();
    assert!(text.contains("New task #3 \"printer colors\" (available, task_id "));
}

#[test]
fn a_new_version_reaches_a_holder_as_a_diff_and_not_after_it_was_imported() {
    let (fixture, mut board) = speclm();
    write(
        &fixture,
        1,
        "lib.py",
        &BASE.replace("3.14 * r * r", "3.1416 * r * r"),
    );
    let first = publish(&mut board, 1, "first", &["lib.py"]);
    // The peer has not imported the file, so it is named without a diff.
    assert_eq!(
        messages(&mut board, 2).unwrap(),
        format!(
            "DeLM board messages for worker 2 (1):\n1. Worker 1 published lib.py, publication {first}. Import it with delm_apply(publication_id={first})."
        )
    );
    apply(&mut board, 2, "import-first", first);

    write(
        &fixture,
        1,
        "lib.py",
        &BASE.replace("3.14 * r * r", "math.pi * r * r"),
    );
    write(&fixture, 1, "other.py", "unrelated = True\n");
    let second = board
        .call(1, "delm_publish", json!({"idempotency_key":"second","summary":"Use math.pi","paths":["lib.py","other.py"],"unfinished":"perimeter still uses 3.14"}))
        .unwrap()["result"]["publication_id"]
        .as_i64()
        .unwrap();
    assert!(board.pending_messages(1).unwrap().is_none());
    let text = messages(&mut board, 2).unwrap();
    let expected = [
        "DeLM board messages for worker 2 (1):".to_owned(),
        format!(
            "1. Worker 1 published a new version of lib.py [draft], publication {second}. It also has files you have not imported: other.py. Import it with delm_apply(publication_id={second}). Unfinished: perimeter still uses 3.14"
        ),
        format!("lib.py: diff from the version you hold (publication {first})"),
        format!("--- publication {first}/lib.py"),
        format!("+++ publication {second}/lib.py"),
        "@@ -1,4 +1,4 @@".to_owned(),
        " def area(r):".to_owned(),
        "-    return 3.1416 * r * r".to_owned(),
        "+    return math.pi * r * r".to_owned(),
        " ".to_owned(),
        " ".to_owned(),
    ];
    assert_eq!(text, expected.join("\n"));
    assert!(board.pending_messages(2).unwrap().is_none());

    // A version the holder imported before delivery has nothing new to say.
    write(
        &fixture,
        1,
        "lib.py",
        &BASE.replace("3.14 * r * r", "math.tau / 2 * r * r"),
    );
    let third = publish(&mut board, 1, "third", &["lib.py"]);
    assert_eq!(rows(&board, "messages"), 3);
    apply(&mut board, 2, "import-third", third);
    assert!(board.pending_messages(2).unwrap().is_none());
    let delivered: i64 = board
        .db
        .query_row("SELECT COUNT(*) FROM messages WHERE delivered=1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(delivered, 3);

    // The holder's own later version goes back to the first author.
    let mine = read(&fixture, 2, "lib.py").replace("2 * 3.14 * r", "math.tau * r");
    write(&fixture, 2, "lib.py", &mine);
    let fourth = publish(&mut board, 2, "fourth", &["lib.py"]);
    let text = messages(&mut board, 1).unwrap();
    assert!(text.contains(&format!(
        "Worker 2 published a new version of lib.py, publication {fourth}."
    )));
    assert!(text.contains(&format!(
        "lib.py: diff from the version you hold (publication {third})"
    )));
    assert!(text.contains("@@ def area(r):\n"));
    assert_eq!(
        apply(&mut board, 1, "import-fourth", fourth)["decisions"],
        json!({"lib.py":"write"})
    );
}

#[test]
fn files_the_peer_has_not_imported_are_announced_by_name_until_it_imports_them() {
    let (fixture, mut board) = speclm();
    // A draft of a new file names what is unfinished.
    write(
        &fixture,
        1,
        "parser.py",
        "def parse(text):\n    return []\n",
    );
    let draft = board
        .call(1, "delm_publish", json!({"idempotency_key":"draft","summary":"Parser draft","paths":["parser.py"],"unfinished":"error recovery"}))
        .unwrap()["result"]["publication_id"]
        .as_i64()
        .unwrap();
    assert_eq!(
        messages(&mut board, 2).unwrap(),
        format!(
            "DeLM board messages for worker 2 (1):\n1. Worker 1 published parser.py [draft], publication {draft}. Import it with delm_apply(publication_id={draft}). Unfinished: error recovery"
        )
    );

    // A long list is cut, a file equal to the starting project is left out,
    // and a deletion is marked.
    let names: Vec<String> = (0..10).map(|index| format!("part{index}.py")).collect();
    for name in &names {
        write(&fixture, 1, name, "ready = True\n");
    }
    let mut paths: Vec<&str> = names.iter().map(String::as_str).collect();
    paths.push("lib.py");
    let many = publish(&mut board, 1, "many", &paths);
    let text = messages(&mut board, 2).unwrap();
    assert!(text.contains(&format!(
        "part7.py and 2 more, publication {many}. Import it with delm_apply(publication_id={many})."
    )));
    assert!(!text.contains("lib.py"));
    fs::remove_file(fixture.workers[0].join("lib.py")).unwrap();
    let removed = publish(&mut board, 1, "removed", &["lib.py"]);
    assert!(
        messages(&mut board, 2)
            .unwrap()
            .ends_with(&format!(
                "1. Worker 1 published lib.py (deleted), publication {removed}. Import it with delm_apply(publication_id={removed})."
            ))
    );

    // Files imported before delivery are no longer news.
    write(
        &fixture,
        1,
        "printer.py",
        "def show(tree):\n    return ''\n",
    );
    let printer = publish(&mut board, 1, "printer", &["printer.py"]);
    apply(&mut board, 2, "import-printer", printer);
    assert!(board.pending_messages(2).unwrap().is_none());
    // The author is never told about its own publication.
    assert!(board.pending_messages(1).unwrap().is_none());
}

#[test]
fn a_version_that_restores_older_content_is_new_but_one_that_changes_nothing_is_not() {
    // A revert after the holder's version is news, and it merges with local edits.
    let (fixture, mut board) = speclm();
    let first_text = BASE.replace("3.14 * r * r", "3.1416 * r * r");
    write(&fixture, 1, "lib.py", &first_text);
    let first = publish(&mut board, 1, "first", &["lib.py"]);
    apply(&mut board, 2, "import-first", first);
    write(
        &fixture,
        1,
        "lib.py",
        &BASE.replace("3.14 * r * r", "math.pi * r * r"),
    );
    let second = publish(&mut board, 1, "second", &["lib.py"]);
    apply(&mut board, 2, "import-second", second);
    messages(&mut board, 2);
    let building = read(&fixture, 2, "lib.py").replace("2 * 3.14 * r", "math.tau * r");
    write(&fixture, 2, "lib.py", &building);
    write(&fixture, 1, "lib.py", &first_text);
    let restored = publish(&mut board, 1, "restored", &["lib.py"]);
    let text = messages(&mut board, 2).unwrap();
    assert!(text.contains(&format!(
        "published a new version of lib.py, publication {restored}."
    )));
    assert!(text.contains("-    return math.pi * r * r\n+    return 3.1416 * r * r\n"));
    assert_eq!(
        apply(&mut board, 2, "import-restored", restored)["decisions"],
        json!({"lib.py":"merged"})
    );
    assert_eq!(
        read(&fixture, 2, "lib.py"),
        "def area(r):\n    return 3.1416 * r * r\n\n\ndef perimeter(r):\n    return math.tau * r\n"
    );

    // Content the holder already built on, published again, says nothing new.
    let (fixture, mut board) = speclm();
    write(&fixture, 1, "lib.py", &first_text);
    let draft = publish(&mut board, 1, "draft", &["lib.py"]);
    apply(&mut board, 2, "import-draft", draft);
    let fixed = first_text.replace("2 * 3.14 * r", "math.tau * r");
    write(&fixture, 2, "lib.py", &fixed);
    publish(&mut board, 2, "fixed", &["lib.py"]);
    messages(&mut board, 1);
    fs::write(fixture.workers[0].join("notes.txt"), "done\n").unwrap();
    let again = publish(&mut board, 1, "again", &["lib.py", "notes.txt"]);
    // Only the file the holder has not imported is announced.
    assert_eq!(
        messages(&mut board, 2).unwrap(),
        format!(
            "DeLM board messages for worker 2 (1):\n1. Worker 1 published notes.txt, publication {again}. Import it with delm_apply(publication_id={again})."
        )
    );
    let result = apply(&mut board, 2, "import-again", again);
    assert_eq!(
        result["decisions"],
        json!({"lib.py":"kept","notes.txt":"write"})
    );
    assert_eq!(read(&fixture, 2, "lib.py"), fixed);
}

#[test]
fn a_copy_restored_to_the_starting_state_by_a_newer_version_is_not_replaced_by_an_older_one() {
    let (fixture, mut board) = speclm();
    write(
        &fixture,
        1,
        "lib.py",
        &BASE.replace("3.14 * r * r", "math.pi * r * r"),
    );
    let changed = publish(&mut board, 1, "changed", &["lib.py"]);
    write(&fixture, 1, "lib.py", BASE);
    let restored = publish(&mut board, 1, "restored", &["lib.py"]);
    apply(&mut board, 2, "import-restored", restored);
    // The copy equals the starting project, but it holds the newer version.
    assert_eq!(read(&fixture, 2, "lib.py"), BASE);
    assert_eq!(
        apply(&mut board, 2, "import-changed", changed)["decisions"],
        json!({"lib.py":"kept"})
    );
    assert_eq!(read(&fixture, 2, "lib.py"), BASE);
}

#[test]
fn a_worker_that_imports_an_older_version_is_told_about_the_newer_one() {
    let (fixture, mut board) = speclm();
    write(
        &fixture,
        1,
        "lib.py",
        &BASE.replace("3.14 * r * r", "3.1416 * r * r"),
    );
    write(&fixture, 1, "notes.txt", "area is approximate\n");
    let first = publish(&mut board, 1, "first", &["lib.py", "notes.txt"]);
    write(
        &fixture,
        1,
        "lib.py",
        &BASE.replace("3.14 * r * r", "math.pi * r * r"),
    );
    let second = publish(&mut board, 1, "second", &["lib.py"]);
    // Both publications are announced before the peer imports either.
    let text = messages(&mut board, 2).unwrap();
    assert!(text.contains(&format!(
        "1. Worker 1 published lib.py, notes.txt, publication {first}."
    )));
    assert!(text.contains(&format!(
        "2. Worker 1 published lib.py, publication {second}."
    )));
    apply(&mut board, 2, "import-first", first);
    let text = messages(&mut board, 2).unwrap();
    assert!(text.contains(&format!(
        "published a new version of lib.py, publication {second}."
    )));
    assert!(text.contains(&format!(
        "diff from the version you hold (publication {first})"
    )));
    // Importing it again queues nothing twice, and the newest version queues nothing.
    apply(&mut board, 2, "import-first-again", first);
    apply(&mut board, 2, "import-second", second);
    assert!(board.pending_messages(2).unwrap().is_none());
}

#[test]
fn a_message_that_cannot_be_rendered_does_not_hold_back_the_others() {
    let (fixture, mut board) = speclm();
    write(&fixture, 1, "lib.py", "first\n");
    let first = publish(&mut board, 1, "first", &["lib.py"]);
    apply(&mut board, 2, "import", first);
    write(&fixture, 1, "lib.py", "second\n");
    let second = publish(&mut board, 1, "second", &["lib.py"]);
    board
        .call(
            1,
            "delm_task_create",
            json!({"idempotency_key":"task","title":"Parser","description":"Write the parser"}),
        )
        .unwrap();
    // The stored versions disappear, so the diff cannot be produced.
    for entry in fs::read_dir(fixture.run.join("board/objects")).unwrap() {
        let path = entry.unwrap().path();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(path).unwrap();
    }
    let text = messages(&mut board, 2).unwrap();
    assert!(text.starts_with("DeLM board messages for worker 2 (2):\n"));
    assert!(text.contains(&format!(
        "1. Your peer published publication {second}. Its details could not be shown here; inspect it with delm_expand(publication_id={second})."
    )));
    assert!(text.contains("2. New task #1 \"Parser\" (available, task_id "));
    assert!(board.pending_messages(2).unwrap().is_none());
}

#[test]
fn a_merge_keeps_the_executable_bit_of_the_side_that_changed_it() {
    let (fixture, mut board) = speclm();
    write(
        &fixture,
        1,
        "lib.py",
        &BASE.replace("3.14 * r * r", "math.pi * r * r"),
    );
    let id = publish(&mut board, 1, "publish", &["lib.py"]);
    let mine = fixture.workers[1].join("lib.py");
    write(
        &fixture,
        2,
        "lib.py",
        &BASE.replace("2 * 3.14 * r", "math.tau * r"),
    );
    fs::set_permissions(&mine, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        apply(&mut board, 2, "import", id)["decisions"],
        json!({"lib.py":"merged"})
    );
    assert_eq!(
        fs::metadata(&mine).unwrap().permissions().mode() & 0o111,
        0o111
    );
    assert!(read(&fixture, 2, "lib.py").contains("math.pi * r * r"));
}

#[test]
fn a_reported_failure_always_reaches_the_peer_with_its_fix() {
    let (fixture, mut board) = speclm();
    write(
        &fixture,
        1,
        "lib.py",
        &BASE.replace("3.14 * r * r", "3.14 * r"),
    );
    let draft = publish(&mut board, 1, "draft", &["lib.py"]);
    apply(&mut board, 2, "import", draft);
    write(&fixture, 2, "lib.py", BASE);
    let fix = board
        .call(2, "delm_publish", json!({"idempotency_key":"fix","summary":"Restore the squared radius","paths":["lib.py"],"failure":"area(2) returns 6.28 instead of 12.56"}))
        .unwrap();
    let id = fix["result"]["publication_id"].as_i64().unwrap();
    assert_eq!(
        fix["board"]["publications"][0]["failure"],
        "area(2) returns 6.28 instead of 12.56"
    );
    let text = messages(&mut board, 1).unwrap();
    assert!(text.starts_with(&format!(
        "DeLM board messages for worker 1 (1):\n1. Worker 2 reported a failure: area(2) returns 6.28 instead of 12.56\nA fix is attached as publication {id}. Import it with delm_apply(publication_id={id}).\nlib.py: diff from the version you hold (publication {draft})\n"
    )));
    assert!(text.contains("-    return 3.14 * r\n+    return 3.14 * r * r\n"));
    assert_eq!(
        apply(&mut board, 1, "import-fix", id)["decisions"],
        json!({"lib.py":"write"})
    );

    // A failure with no fix, about a file the peer never shared, still arrives.
    board
        .call(1, "delm_publish", json!({"idempotency_key":"report","summary":"Perimeter is wrong","paths":[],"failure":"perimeter(1) is off by a factor of two"}))
        .unwrap();
    assert_eq!(
        messages(&mut board, 2).unwrap(),
        "DeLM board messages for worker 2 (1):\n1. Worker 1 reported a failure: perimeter(1) is off by a factor of two"
    );
}

#[test]
fn a_diff_follows_the_readers_file_permissions() {
    let (fixture, mut board) = speclm();
    write(&fixture, 1, "lib.py", "first\n");
    let first = publish(&mut board, 1, "first", &["lib.py"]);
    apply(&mut board, 2, "import", first);
    write(&fixture, 1, "lib.py", "second\n");
    publish(&mut board, 1, "second", &["lib.py"]);
    board.set_worker_scopes(2, Vec::new()).unwrap();
    let text = messages(&mut board, 2).unwrap();
    assert!(text.contains("your file permissions do not allow showing it"));
    assert!(!text.contains("second\n"));
}

#[test]
fn classic_tool_definitions_are_those_released_before_speclm() {
    let text = serde_json::to_string(&tool_definitions(Mode::Classic)).unwrap();
    assert_eq!(text.len(), 14616);
    assert_eq!(
        format!("{:x}", Sha256::digest(text.as_bytes())),
        "d3c1cc44a712b93682b18fb1d0634a0e54cf0b6919c1753d48b2cc3e8995a057"
    );
}

#[test]
fn speclm_tool_definitions_add_failure_reports_and_describe_merging_imports() {
    let classic = tool_definitions(Mode::Classic);
    let speclm = tool_definitions(Mode::SpecLm);
    let tool = |tools: &[Value], name: &str| {
        tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(
        classic.iter().map(|tool| &tool["name"]).collect::<Vec<_>>(),
        speclm.iter().map(|tool| &tool["name"]).collect::<Vec<_>>()
    );
    for (old, new) in classic.iter().zip(&speclm) {
        if !["delm_publish", "delm_apply"].contains(&old["name"].as_str().unwrap()) {
            assert_eq!(old, new);
        }
    }
    let publish = tool(&speclm, "delm_publish");
    assert_eq!(
        publish["inputSchema"]["properties"]["failure"]["maxLength"],
        2048
    );
    assert!(
        tool(&classic, "delm_publish")["inputSchema"]["properties"]
            .get("failure")
            .is_none()
    );
    assert!(
        tool(&speclm, "delm_apply")["description"]
            .as_str()
            .unwrap()
            .contains("merged")
    );
}

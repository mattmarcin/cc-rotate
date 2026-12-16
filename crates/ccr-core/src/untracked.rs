//! Sessions of the rotation profile that spend the account in use without reporting it (spec
//! section 20.6). Claude Code runs the status line in its terminal interface only, so a session
//! another program drives (the Agent SDK, `claude -p`) never says how much is used. Its
//! transcript still grows as it works, which is how it is noticed here.

use std::ffi::OsStr;
use std::path::Path;
use std::time::UNIX_EPOCH;

use anyhow::Result;

use crate::paths::Paths;
use crate::store::{SESSION_SEEN_REFRESH_MS, Store};

/// A session counts as reporting when its status line last did no longer than this before its
/// transcript was written: the status line runs every 30 s, but the store notes an unchanged
/// report only every `SESSION_SEEN_REFRESH_MS`.
const REPORTS_WITHIN_MS: i64 = SESSION_SEEN_REFRESH_MS + 2 * 60_000;
/// How deep below a session's folder its subagents' transcripts are looked for.
const SUBAGENT_DEPTH: usize = 3;

/// Whether a session wrote its transcript after `since_ms` without its status line reporting
/// around that time. Reads file times only, never what the transcripts say. A folder that cannot
/// be read has no such session.
pub fn working_since(store: &Store, paths: &Paths, since_ms: i64) -> Result<bool> {
    for project in entries(&paths.profile_dir.join("projects")) {
        // `<session id>.jsonl`, and the session's subagents in `<session id>/`.
        for entry in entries(&project.path()) {
            let path = entry.path();
            let written = if path.is_dir() {
                last_written(&path, SUBAGENT_DEPTH)
            } else {
                transcript_written(&entry)
            };
            let Some(written) = written.filter(|&t| t > since_ms) else {
                continue;
            };
            let Some(session) = path.file_stem().and_then(OsStr::to_str) else {
                continue;
            };
            if !store.session_reported_since(session, written - REPORTS_WITHIN_MS)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn entries(dir: &Path) -> impl Iterator<Item = std::fs::DirEntry> {
    std::fs::read_dir(dir).into_iter().flatten().flatten()
}

/// When the latest transcript in `dir` was written (epoch ms).
fn last_written(dir: &Path, depth: usize) -> Option<i64> {
    entries(dir)
        .filter_map(|e| {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                (depth > 0).then(|| last_written(&e.path(), depth - 1))?
            } else {
                transcript_written(&e)
            }
        })
        .max()
}

fn transcript_written(entry: &std::fs::DirEntry) -> Option<i64> {
    if entry.path().extension() != Some(OsStr::new("jsonl")) {
        return None;
    }
    let modified = entry.metadata().ok()?.modified().ok()?;
    i64::try_from(modified.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::SampleWindow;
    use std::time::{Duration, SystemTime};

    const NOW: i64 = 1_800_000_000_000;

    struct Env {
        _root: tempfile::TempDir,
        paths: Paths,
        store: Store,
    }

    fn env() -> Env {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::new(root.path().join("data"), root.path().join("profile"));
        let store = Store::open(&paths.store_db()).unwrap();
        Env {
            _root: root,
            paths,
            store,
        }
    }

    /// Write `file` in the profile's `projects/C--p/`, last changed at `at_ms`.
    fn write(e: &Env, file: &str, at_ms: i64) {
        let path = e.paths.profile_dir.join("projects/C--p").join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let f = std::fs::File::create(&path).unwrap();
        let at: SystemTime = UNIX_EPOCH + Duration::from_millis(at_ms as u64);
        f.set_modified(at).unwrap();
    }

    fn reports(e: &Env, session: &str, at_ms: i64) {
        let windows = [SampleWindow {
            name: "five_hour".into(),
            pct: 10.0,
            resets_at: None,
        }];
        e.store
            .note_session_reading(session, "p1", &windows, at_ms)
            .unwrap();
    }

    fn working(e: &Env, since_ms: i64) -> bool {
        working_since(&e.store, &e.paths, since_ms).unwrap()
    }

    #[test]
    fn a_session_without_a_status_line_is_noticed_while_it_writes() {
        let e = env();
        assert!(!working(&e, 0), "no projects folder");
        write(&e, "s1.jsonl", NOW);
        assert!(working(&e, NOW - 1000));
        assert!(!working(&e, NOW), "nothing since");
    }

    #[test]
    fn a_session_that_reports_is_left_to_its_status_line() {
        let e = env();
        write(&e, "s1.jsonl", NOW);
        // The store refreshes an unchanged report only every `SESSION_SEEN_REFRESH_MS`.
        reports(&e, "s1", NOW - SESSION_SEEN_REFRESH_MS - 30_000);
        assert!(!working(&e, NOW - 1000));
        write(&e, "s2.jsonl", NOW);
        assert!(working(&e, NOW - 1000), "another session does not report");
    }

    #[test]
    fn a_session_taken_over_without_a_status_line_is_noticed() {
        let e = env();
        reports(&e, "s1", NOW - 3_600_000);
        write(&e, "s1.jsonl", NOW);
        assert!(working(&e, NOW - 1000));
    }

    #[test]
    fn a_subagents_work_counts_for_its_session() {
        let e = env();
        write(&e, "s1.jsonl", NOW - 600_000);
        write(&e, "s1/subagents/agent-a.jsonl", NOW);
        assert!(working(&e, NOW - 1000));
        reports(&e, "s1", NOW);
        assert!(!working(&e, NOW - 1000));
    }

    #[test]
    fn only_transcripts_count() {
        let e = env();
        write(&e, "memory/MEMORY.md", NOW);
        write(&e, "s1/tool-results/out.txt", NOW);
        assert!(!working(&e, 0));
    }
}

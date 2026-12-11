use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Claude Code names a session twice: once from the model, once from the user's
/// `/rename`. Both land in the session transcript as their own record.
#[derive(Debug, Deserialize)]
struct TitleRecord {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "sessionId", default)]
    session_id: String,
    #[serde(rename = "customTitle")]
    custom: Option<String>,
    #[serde(rename = "aiTitle")]
    ai: Option<String>,
}

const CUSTOM_KIND: &str = "custom-title";
const AI_KIND: &str = "ai-title";

/// Both record types end on this, and no other key in a transcript does. A
/// transcript is mostly assistant turns and tool output, so skipping the JSON
/// parse for lines that cannot be a title is what keeps the scan cheap.
const MARKER: &str = "-title\"";

/// Claude Code rewrites both records on every turn, so the current name sits at
/// the end of the transcript: across 377MB of named transcripts here, the last
/// one was never more than 31KB from the end. Reading a window instead of the
/// file turns hundreds of megabytes into a few, and a window far larger than
/// the observed distance costs nothing to read.
const TAIL: u64 = 256 * 1024;

/// Adds the session's name to each fzf line as a column of its own, after the
/// project. fzf matches on the columns it displays, so a name has to be in the
/// line to be searchable; a session without one keeps an empty column and
/// reads as it did before.
pub fn insert_names(lines: &mut [String], config_dir: &Path) {
    let listed: HashSet<&str> = lines
        .iter()
        .filter_map(|line| line.split('\t').next())
        .collect();
    let titles = read_titles(&config_dir.join("projects"), &listed);
    for line in lines.iter_mut() {
        let session_id = line.split('\t').next().unwrap_or_default();
        // fzf reads one session per line and one column per tab, so either
        // character in a name would split the row and break the selection.
        let name = titles
            .get(session_id)
            .map(|name| name.replace(['\t', '\n'], " "))
            .unwrap_or_default();
        let mut fields: Vec<&str> = line.split('\t').collect();
        fields.insert(NAME_FIELD - 1, &name);
        *line = fields.join("\t");
    }
}

/// 1-based, the way fzf counts `--with-nth`: after the session id, date and
/// project, and ahead of the first message.
const NAME_FIELD: usize = 4;

/// Session names by session id, preferring the user's `/rename` over the
/// generated name the way Claude Code's own session list does.
///
/// Only the transcripts of listed sessions are read. `projects/` also holds
/// sessions that `history.jsonl` never records, two in three of them on one
/// machine, and a name nobody sees is not worth reading.
fn read_titles(projects: &Path, listed: &HashSet<&str>) -> HashMap<String, String> {
    let mut names = Names::default();
    for file in transcripts(projects) {
        let Some(session_id) = file.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if listed.contains(session_id) {
            read_file(&file, session_id, TAIL, &mut names);
        }
    }
    names.ai.extend(names.custom);
    names.ai
}

#[derive(Default)]
struct Names {
    ai: HashMap<String, String>,
    custom: HashMap<String, String>,
}

/// The window is where the name is expected, not where it has to be: a session
/// whose last turns were one huge tool result, or a transcript from a Claude
/// Code that wrote the record once, still gets its name from the whole file.
fn read_file(file: &Path, session_id: &str, tail: u64, names: &mut Names) {
    if let Some(window) = read_tail(file, tail) {
        if scan(&window, session_id, names) {
            return;
        }
    }
    let Ok(content) = std::fs::read_to_string(file) else {
        return;
    };
    scan(&content, session_id, names);
}

/// The last `tail` bytes, minus the line the window opens in the middle of.
/// `None` for a file that is no larger than the window, which is read whole.
fn read_tail(file: &Path, tail: u64) -> Option<String> {
    let mut handle = std::fs::File::open(file).ok()?;
    if handle.metadata().ok()?.len() <= tail {
        return None;
    }
    handle.seek(SeekFrom::End(-(tail as i64))).ok()?;
    let mut window = Vec::new();
    handle.read_to_end(&mut window).ok()?;
    let text = String::from_utf8_lossy(&window).into_owned();
    // A half line is not a record, and a record cut in half is not a name.
    Some(text.split_once('\n')?.1.to_string())
}

/// Whether `content` named the session.
fn scan(content: &str, session_id: &str, names: &mut Names) -> bool {
    let mut found = false;
    for line in content.lines().filter(|line| line.contains(MARKER)) {
        let Ok(record) = serde_json::from_str::<TitleRecord>(line) else {
            continue;
        };
        // A transcript can carry copies of another session's title records,
        // which go stale once that session is renamed. Only a session's own
        // transcript names it, so the order files are read in cannot matter.
        if record.session_id != session_id {
            continue;
        }
        // A rename recorded after another rename wins; a generated name never
        // overrides a rename, however late it arrives — and it does arrive
        // later, since Claude Code keeps writing both records to the end.
        match (record.kind.as_str(), record.custom, record.ai) {
            (CUSTOM_KIND, Some(title), _) => names.custom.insert(record.session_id, title),
            (AI_KIND, _, Some(title)) => names.ai.insert(record.session_id, title),
            _ => continue,
        };
        found = true;
    }
    found
}

/// Every `projects/<project>/<session id>.jsonl`. Subagent transcripts sit one
/// level deeper and carry no title records, so one level is enough.
fn transcripts(projects: &Path) -> Vec<PathBuf> {
    let Ok(dirs) = std::fs::read_dir(projects) else {
        return Vec::new();
    };
    dirs.flatten()
        .filter_map(|dir| std::fs::read_dir(dir.path()).ok())
        .flat_map(|files| files.flatten())
        .map(|file| file.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A config directory laid out the way Claude Code lays out its own, so a
    /// test can hand either it or its `projects` to the code under test.
    fn temp_config(label: &str) -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("clauhist-titles-{label}-{id}"));
        std::fs::create_dir_all(dir.join("projects").join("-home-user-project")).unwrap();
        dir
    }

    fn write_transcript(config: &Path, session_id: &str, lines: &[&str]) -> PathBuf {
        let file = config
            .join("projects")
            .join("-home-user-project")
            .join(format!("{session_id}.jsonl"));
        std::fs::write(&file, format!("{}\n", lines.join("\n"))).unwrap();
        file
    }

    fn ai(session_id: &str, title: &str) -> String {
        format!(r#"{{"type":"ai-title","aiTitle":"{title}","sessionId":"{session_id}"}}"#)
    }

    fn custom(session_id: &str, title: &str) -> String {
        format!(r#"{{"type":"custom-title","customTitle":"{title}","sessionId":"{session_id}"}}"#)
    }

    fn listed<'a>(session_ids: &[&'a str]) -> HashSet<&'a str> {
        session_ids.iter().copied().collect()
    }

    #[test]
    fn read_titles_skips_the_transcripts_of_unlisted_sessions() {
        let config = temp_config("unlisted");
        write_transcript(&config, "alpha", &[&custom("alpha", "shown")]);
        write_transcript(&config, "beta", &[&custom("beta", "never listed")]);

        let titles = read_titles(&config.join("projects"), &listed(&["alpha"]));

        assert_eq!(titles.len(), 1);
        assert_eq!(titles.get("alpha"), Some(&"shown".to_string()));
        std::fs::remove_dir_all(config).unwrap();
    }

    /// Another transcript may still hold the name a session had before its
    /// latest rename; which file is read last must not decide the name.
    #[test]
    fn read_titles_ignores_a_copy_of_another_sessions_title() {
        let config = temp_config("copy");
        write_transcript(&config, "alpha", &[&custom("alpha", "current")]);
        write_transcript(&config, "omega", &[&custom("alpha", "stale")]);

        let titles = read_titles(&config.join("projects"), &listed(&["alpha", "omega"]));

        assert_eq!(titles.get("alpha"), Some(&"current".to_string()));
        assert!(!titles.contains_key("omega"));
        std::fs::remove_dir_all(config).unwrap();
    }

    #[test]
    fn read_titles_prefers_the_rename_over_a_later_generated_name() {
        let config = temp_config("rename");
        write_transcript(
            &config,
            "alpha",
            &[
                &ai("alpha", "Generated first"),
                &custom("alpha", "backlog"),
                &custom("alpha", "baklog"),
                // Claude Code writes this after the rename on every turn.
                &ai("alpha", "Generated later"),
            ],
        );

        let titles = read_titles(&config.join("projects"), &listed(&["alpha"]));

        assert_eq!(titles.get("alpha"), Some(&"baklog".to_string()));
        std::fs::remove_dir_all(config).unwrap();
    }

    #[test]
    fn read_titles_falls_back_to_the_generated_name_and_takes_the_last_one() {
        let config = temp_config("generated");
        write_transcript(
            &config,
            "beta",
            &[&ai("beta", "First guess"), &ai("beta", "Better guess")],
        );

        let titles = read_titles(&config.join("projects"), &listed(&["beta"]));

        assert_eq!(titles.get("beta"), Some(&"Better guess".to_string()));
        std::fs::remove_dir_all(config).unwrap();
    }

    /// A session that talks about the record format must not be named by its
    /// own transcript: the marker appears in plain user text too.
    #[test]
    fn read_titles_ignores_records_that_only_mention_a_title() {
        let config = temp_config("mention");
        write_transcript(
            &config,
            "gamma",
            &[
                r#"{"type":"user","sessionId":"gamma","message":{"role":"user","content":"grep for \"type\":\"ai-title\" in the transcripts"}}"#,
                r#"{"type":"assistant","sessionId":"gamma","customTitle":"not a title record"}"#,
            ],
        );

        let titles = read_titles(&config.join("projects"), &listed(&["gamma"]));

        assert!(titles.is_empty());
        std::fs::remove_dir_all(config).unwrap();
    }

    #[test]
    fn read_tail_opens_the_window_on_a_line_boundary() {
        let config = temp_config("window");
        let padding = "x".repeat(500);
        let file = write_transcript(
            &config,
            "delta",
            &[&ai("delta", "Named long ago"), &padding, &padding, &padding],
        );

        let window = read_tail(&file, 800).unwrap();

        // Whatever the window cut in half is gone, so no line is a fragment
        // and no record can be half-read.
        assert!(window.lines().all(|line| line == padding));
        std::fs::remove_dir_all(config).unwrap();
    }

    #[test]
    fn read_tail_leaves_a_file_that_fits_in_the_window_to_be_read_whole() {
        let config = temp_config("small");
        let file = write_transcript(&config, "delta", &[&ai("delta", "Short session")]);

        assert!(read_tail(&file, TAIL).is_none());
        std::fs::remove_dir_all(config).unwrap();
    }

    #[test]
    fn read_file_finds_a_name_in_a_transcript_larger_than_the_window() {
        let config = temp_config("tail");
        let file = write_transcript(
            &config,
            "zeta",
            &["z".repeat(8192).as_str(), &ai("zeta", "Named just now")],
        );
        let mut names = Names::default();

        read_file(&file, "zeta", 1024, &mut names);

        assert_eq!(names.ai.get("zeta"), Some(&"Named just now".to_string()));
        std::fs::remove_dir_all(config).unwrap();
    }

    /// The window is an expectation, not a contract: a name further back than
    /// the window still has to be found.
    #[test]
    fn read_file_falls_back_to_the_whole_file_when_the_window_has_no_title() {
        let config = temp_config("fallback");
        let file = write_transcript(
            &config,
            "epsilon",
            &[&ai("epsilon", "Named long ago"), &"y".repeat(8192)],
        );
        let mut names = Names::default();

        read_file(&file, "epsilon", 1024, &mut names);

        assert_eq!(names.ai.get("epsilon"), Some(&"Named long ago".to_string()));
        std::fs::remove_dir_all(config).unwrap();
    }

    #[test]
    fn read_file_falls_back_when_the_window_names_only_another_session() {
        let config = temp_config("foreign");
        let file = write_transcript(
            &config,
            "eta",
            &[
                &ai("eta", "Named long ago"),
                &"y".repeat(8192),
                &ai("alpha", "Copied from elsewhere"),
            ],
        );
        let mut names = Names::default();

        read_file(&file, "eta", 1024, &mut names);

        assert_eq!(names.ai.get("eta"), Some(&"Named long ago".to_string()));
        assert!(!names.ai.contains_key("alpha"));
        std::fs::remove_dir_all(config).unwrap();
    }

    #[test]
    fn read_titles_is_empty_without_a_projects_directory() {
        assert!(read_titles(
            &std::env::temp_dir().join("clauhist-titles-missing"),
            &listed(&["alpha"])
        )
        .is_empty());
    }

    #[test]
    fn insert_names_adds_an_empty_column_for_an_unnamed_session() {
        let config = temp_config("insert");
        write_transcript(&config, "alpha", &[&custom("alpha", "baklog")]);
        let mut lines = vec![
            "alpha\t2026-10-31 12:00\t✓ /home/user/project\thello\t(3)".to_string(),
            "beta\t2026-10-30 09:00\t✓ /home/user/other\thi\t(1)".to_string(),
        ];

        insert_names(&mut lines, &config);

        assert_eq!(
            lines[0],
            "alpha\t2026-10-31 12:00\t✓ /home/user/project\tbaklog\thello\t(3)"
        );
        assert_eq!(
            lines[1],
            "beta\t2026-10-30 09:00\t✓ /home/user/other\t\thi\t(1)"
        );
        // fzf's --with-nth has to list every field a line now reaches.
        assert_eq!(lines[0].split('\t').count(), 6);
        std::fs::remove_dir_all(config).unwrap();
    }

    /// Escaped in the JSON, so the name itself holds a real newline and tab.
    #[test]
    fn insert_names_keeps_a_name_with_a_newline_or_tab_on_one_row() {
        let config = temp_config("control");
        write_transcript(
            &config,
            "alpha",
            &[&custom("alpha", r"two\nlines\tand a tab")],
        );
        let mut lines =
            vec!["alpha\t2026-10-31 12:00\t✓ /home/user/project\thello\t(3)".to_string()];

        insert_names(&mut lines, &config);

        assert_eq!(
            lines[0],
            "alpha\t2026-10-31 12:00\t✓ /home/user/project\ttwo lines and a tab\thello\t(3)"
        );
        std::fs::remove_dir_all(config).unwrap();
    }
}

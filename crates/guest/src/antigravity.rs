//! What the model answered in a headless run of Antigravity, which its
//! print mode can leave out.
//!
//! When a turn ends, print mode prints what its own copy of the turn holds.
//! The updates of that copy come on another thread, so on a busy machine the
//! copy can miss the last of them, and the run then exits 0 with an answer
//! that is cut short, or with none. The conversation's transcript is written
//! before the turn ends, so it has every answer.
//!
//! A transcript has a JSON object to a line, one for each step. A turn
//! starts with a step that holds the user's prompt, and print mode prints
//! the text of each of the model's responses after it, with a newline after
//! each. A subagent has a transcript of its own, with no prompt from the
//! user.

use crate::agent::open_unfollowed;
use extensions::json::{self, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Where a conversation's transcript is, beneath its own directory.
const TRANSCRIPT: &str = ".system_generated/logs/transcript_full.jsonl";

/// The transcripts beneath a directory that has one directory for each
/// conversation, and how long each was before the run.
pub struct Transcripts {
    directory: PathBuf,
    before: BTreeMap<PathBuf, u64>,
}

impl Transcripts {
    /// The transcripts beneath `directory`, before the run.
    pub fn before_run(directory: &Path) -> Transcripts {
        Transcripts {
            directory: directory.to_owned(),
            before: lengths(directory),
        }
    }

    /// What the model answered in the run's turn after `printed`, which is
    /// what Antigravity printed. Nothing when the transcripts don't tell:
    /// when what they say the model answered doesn't start with `printed`,
    /// or when a prompt from the user is new in none of them, or in two.
    pub fn unprinted(&self, printed: &[u8]) -> Vec<u8> {
        let mut answers = (lengths(&self.directory).into_iter()).filter_map(|(path, length)| {
            let before = self.before.get(&path).copied().unwrap_or(0);
            if length <= before {
                return None;
            }
            answer_after(&path, before).ok().flatten()
        });
        match (answers.next(), answers.next()) {
            (Some(answer), None) => (answer.strip_prefix(printed)).unwrap_or_default().to_vec(),
            _ => Vec::new(),
        }
    }
}

/// The transcript of each conversation beneath `directory` that has one, and
/// its length.
fn lengths(directory: &Path) -> BTreeMap<PathBuf, u64> {
    let Ok(conversations) = fs::read_dir(directory) else {
        return BTreeMap::new();
    };
    (conversations.flatten())
        .filter_map(|conversation| {
            let path = conversation.path().join(TRANSCRIPT);
            let metadata = path.symlink_metadata().ok()?;
            metadata.is_file().then_some((path, metadata.len()))
        })
        .collect()
}

/// The [`answer`] in what the transcript at `path` has after its first
/// `before` bytes.
fn answer_after(path: &Path, before: u64) -> io::Result<Option<Vec<u8>>> {
    let mut transcript = open_unfollowed(path)?;
    transcript.seek(SeekFrom::Start(before))?;
    answer(BufReader::new(transcript))
}

/// What print mode prints of the last turn in `steps`, or `None` when the
/// user started none there.
fn answer(steps: impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut answer: Option<Vec<u8>> = None;
    for line in steps.lines() {
        let step = json::parse(&line?).ok_or(io::ErrorKind::InvalidData)?;
        let member = |name| step.get(name).and_then(Value::as_str);
        match (member("source"), member("type"), member("status")) {
            (Some("USER_EXPLICIT"), Some("USER_INPUT"), _) => answer = Some(Vec::new()),
            (Some("MODEL"), Some("PLANNER_RESPONSE"), Some("DONE")) => {
                let text = member("content").unwrap_or_default();
                if let (Some(answer), false) = (&mut answer, text.is_empty()) {
                    answer.extend_from_slice(text.as_bytes());
                    answer.push(b'\n');
                }
            }
            _ => {}
        }
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const PROMPT: &str = r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>\nGo.\n</USER_REQUEST>"}"#;
    const LOOKS: &str = r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"First I look.","tool_calls":[{"name":"run_command","args":{}}]}"#;
    const RAN: &str = r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","exit_code":0,"content":"Command exited with code 0."}"#;
    const ANSWERS: &str = r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"It is \"é\".\n\n- one\n"}"#;
    const ANSWER: &str = "It is \"é\".\n\n- one\n\n";

    /// The directory that Antigravity keeps conversations in, for a test.
    struct Brain(PathBuf);

    impl Brain {
        fn new(name: &str) -> Brain {
            let name = format!("ap-transcripts-{name}-{}", std::process::id());
            let path = std::env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&path);
            Brain(path)
        }

        /// Where `conversation` has its transcript, in a directory that
        /// exists.
        fn path(&self, conversation: &str) -> PathBuf {
            let path = self.0.join(conversation).join(TRANSCRIPT);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            path
        }

        /// Adds `steps` to the transcript of `conversation`.
        fn add(&self, conversation: &str, steps: &[&str]) {
            let mut file = (fs::File::options().append(true).create(true))
                .open(self.path(conversation))
                .unwrap();
            for step in steps {
                writeln!(file, "{step}").unwrap();
            }
        }

        fn before_run(&self) -> Transcripts {
            Transcripts::before_run(&self.0)
        }
    }

    impl Drop for Brain {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn unprinted(run: &Transcripts, printed: &str) -> String {
        String::from_utf8(run.unprinted(printed.as_bytes())).unwrap()
    }

    #[test]
    fn what_print_mode_left_out_is_the_rest_of_the_turn_s_responses() {
        let brain = Brain::new("rest");
        let run = brain.before_run();
        // A run that made no conversation has nothing more to print.
        assert_eq!(unprinted(&run, ""), "");
        brain.add("a", &[PROMPT, LOOKS, RAN, ANSWERS]);
        let whole = format!("First I look.\n{ANSWER}");
        assert_eq!(unprinted(&run, ""), whole);
        assert_eq!(unprinted(&run, "First I look.\n"), ANSWER);
        assert_eq!(unprinted(&run, &whole), "");
        // What was printed isn't what the transcript says, so it can't tell
        // what is missing.
        assert_eq!(unprinted(&run, "Something else.\n"), "");
        assert_eq!(unprinted(&run, &format!("{whole}More.\n")), "");
    }

    #[test]
    fn only_what_the_run_added_to_a_transcript_counts() {
        let brain = Brain::new("resumed");
        brain.add("old", &[PROMPT, ANSWERS]);
        brain.add("resumed", &[PROMPT, ANSWERS]);
        let run = brain.before_run();
        assert_eq!(unprinted(&run, ""), "");
        brain.add("resumed", &[PROMPT, LOOKS]);
        assert_eq!(unprinted(&run, ""), "First I look.\n");
    }

    #[test]
    fn only_one_conversation_with_a_prompt_from_the_user_tells() {
        let subagent = PROMPT.replace("USER_EXPLICIT", "SYSTEM");
        let brain = Brain::new("subagent");
        let run = brain.before_run();
        brain.add("subagent", &[&subagent, LOOKS]);
        assert_eq!(unprinted(&run, ""), "");
        brain.add("root", &[PROMPT, ANSWERS]);
        assert_eq!(unprinted(&run, ""), ANSWER);
        // Another run of Antigravity beside this one makes two.
        brain.add("beside", &[PROMPT, LOOKS]);
        assert_eq!(unprinted(&run, ""), "");
    }

    #[test]
    fn a_response_counts_only_when_print_mode_prints_it() {
        let blank = LOOKS.replace("First I look.", r"  \n");
        let empty = LOOKS.replace("First I look.", "");
        let failed = LOOKS.replace("DONE", "ERROR");
        let notice = r#"{"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"A task ended."}"#;
        let brain = Brain::new("printed");
        let run = brain.before_run();
        brain.add("a", &[PROMPT, &blank, &empty, &failed, notice, LOOKS]);
        assert_eq!(unprinted(&run, ""), "  \n\nFirst I look.\n");
    }

    #[test]
    fn a_transcript_that_is_no_plain_file_of_json_tells_nothing() {
        let brain = Brain::new("odd");
        let run = brain.before_run();
        brain.add("a", &[PROMPT, LOOKS, r#"{"source":"MOD"#]);
        assert_eq!(unprinted(&run, ""), "");
        let plain = brain.path("a");
        fs::write(&plain, format!("{PROMPT}\n{LOOKS}\n")).unwrap();
        assert_eq!(unprinted(&run, ""), "First I look.\n");
        // Neither a symlink to it nor a directory makes it two.
        std::os::unix::fs::symlink(&plain, brain.path("linked")).unwrap();
        fs::create_dir(brain.path("directory")).unwrap();
        assert_eq!(unprinted(&run, ""), "First I look.\n");
    }
}

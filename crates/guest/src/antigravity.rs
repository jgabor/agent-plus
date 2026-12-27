//! What the model answered in a headless run of Antigravity, which its
//! print mode can leave out.
//!
//! Print mode prints the answer from its own copy of the turn, until the turn
//! ends. The updates of that copy come on another thread, so on a busy
//! machine the copy can miss the last of them, and the run then exits 0 with
//! an answer that is cut short, or with none. The conversation's transcript is written
//! before the turn ends, so it has every answer.
//!
//! A transcript has a JSON object to a line, one for each step. A turn
//! starts with a step that holds the user's prompt, and print mode prints
//! the text of each of the model's responses after it, without the model's
//! `<thought>`s, and with a newline after each. A tool call that only the
//! user could approve ends the turn, and print mode prints nothing that the
//! model says to that. A subagent has a transcript of its own, with no prompt
//! from the user.

use crate::agent::open_unfollowed;
use extensions::json::{self, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind::{InvalidData, NotFound};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Where a conversation's transcript is, beneath its own directory.
const TRANSCRIPT: &str = ".system_generated/logs/transcript_full.jsonl";

/// The transcripts beneath a directory that has one directory for each
/// conversation, and how long each was before the run.
#[derive(Clone)]
pub struct Transcripts {
    directory: PathBuf,
    before: BTreeMap<PathBuf, u64>,
}

impl Transcripts {
    /// The transcripts beneath `directory`, before the run.
    pub fn before_run(directory: &Path) -> Transcripts {
        Transcripts {
            directory: directory.to_owned(),
            before: lengths(directory).unwrap_or_default(),
        }
    }

    /// Whether the run has begun a turn. Antigravity 1.5.30 writes a turn's
    /// first step only once its MCP servers have started or failed. True
    /// when that can't be told, as when a rule in `PERMISSIONS` denies the
    /// transcripts.
    pub fn have_a_turn(&self) -> bool {
        lengths(&self.directory).map_or(true, |lengths| {
            (lengths.iter()).any(|(path, length)| *length > self.length_before(path))
        })
    }

    /// How long the transcript at `path` was before the run.
    fn length_before(&self, path: &Path) -> u64 {
        self.before.get(path).copied().unwrap_or(0)
    }

    /// What the model answered in the run's turn after `printed`, which is
    /// what Antigravity printed. Nothing when the transcripts don't tell:
    /// when what they say the model answered doesn't start with `printed`,
    /// or when a prompt from the user is new in none of them, or in two. An
    /// error, for the user, when one of them can't be read, as when a rule in
    /// `PERMISSIONS` denies it.
    pub fn unprinted(&self, printed: &[u8]) -> Result<Vec<u8>, String> {
        let answers = self.answers().map_err(|error| {
            format!(
                "the answer may be cut short, because Antigravity's transcript in {} can't be read: {error}",
                self.directory.display()
            )
        })?;
        Ok(match &answers[..] {
            [answer] => (answer.strip_prefix(printed)).unwrap_or_default().to_vec(),
            _ => Vec::new(),
        })
    }

    /// The [`answer`] in what the run added to each transcript that has one
    /// there.
    fn answers(&self) -> io::Result<Vec<Vec<u8>>> {
        let mut answers = Vec::new();
        for (path, length) in lengths(&self.directory)? {
            let before = self.length_before(&path);
            if length <= before {
                continue;
            }
            match answer_in(&path, before, length - before) {
                Ok(answer) => answers.extend(answer),
                // It was read, but isn't a transcript, or is no longer there.
                Err(error) if matches!(error.kind(), InvalidData | NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(answers)
    }
}

/// The transcript of each conversation beneath `directory` that has one, and
/// its length. None when there is no `directory`.
fn lengths(directory: &Path) -> io::Result<BTreeMap<PathBuf, u64>> {
    let conversations = match fs::read_dir(directory) {
        Err(error) if error.kind() == NotFound => return Ok(BTreeMap::new()),
        conversations => conversations?,
    };
    let mut lengths = BTreeMap::new();
    for conversation in conversations {
        let path = conversation?.path().join(TRANSCRIPT);
        if let Ok(metadata) = path.symlink_metadata()
            && metadata.is_file()
        {
            lengths.insert(path, metadata.len());
        }
    }
    Ok(lengths)
}

/// The [`answer`] in the `added` bytes that the transcript at `path` has after
/// its first `before`.
fn answer_in(path: &Path, before: u64, added: u64) -> io::Result<Option<Vec<u8>>> {
    let mut transcript = open_unfollowed(path)?;
    transcript.seek(SeekFrom::Start(before))?;
    answer(BufReader::new(transcript.take(added)))
}

/// What print mode prints of the last turn in `steps`, or `None` when the
/// user started none there.
fn answer(steps: impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut answer: Option<Vec<u8>> = None;
    let mut denied = false;
    for line in steps.lines() {
        let step = json::parse(&line?).ok_or(InvalidData)?;
        let member = |name| step.get(name).and_then(Value::as_str);
        match (member("source"), member("type"), member("status")) {
            (Some("USER_EXPLICIT"), Some("USER_INPUT"), _) => {
                answer = Some(Vec::new());
                denied = false;
            }
            (Some("MODEL"), Some("PLANNER_RESPONSE"), Some("DONE")) if !denied => {
                let text = without_thoughts(member("content").unwrap_or_default());
                if let (Some(answer), false) = (&mut answer, text.is_empty()) {
                    answer.extend_from_slice(text.as_bytes());
                    answer.push(b'\n');
                }
            }
            // A denial cancels the turn's other calls, and can cancel its own
            // before the reason is in the transcript. One by a rule in the
            // settings has another reason, and the turn goes on.
            (_, _, Some("CANCELED")) => denied = true,
            (_, _, Some("ERROR")) => {
                let reason = member("error").unwrap_or_default();
                denied |= reason.contains("user denied permission");
            }
            _ => {}
        }
    }
    Ok(answer)
}

/// `text` without what is in each `<thought>`, up to its `</thought>` or the
/// end.
fn without_thoughts(text: &str) -> String {
    let (mut kept, mut rest) = (String::new(), text);
    while let Some((before, thought)) = rest.split_once("<thought>") {
        kept.push_str(before);
        rest = (thought.split_once("</thought>")).map_or("", |(_, after)| after);
    }
    kept + rest
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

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
            // A test can take the right to list it.
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn unprinted(run: &Transcripts, printed: &str) -> String {
        String::from_utf8(run.unprinted(printed.as_bytes()).unwrap()).unwrap()
    }

    // spec(Run under Antigravity): It prints nothing more when that transcript doesn't start with what was printed, or when another conversation in the guest got a prompt during the run, such as from an `agy -p` that the agent ran.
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
        assert_eq!(unprinted(&run, "First I lo"), whole["First I lo".len()..]);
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

    // spec(Run under Antigravity): It prints nothing more when that transcript doesn't start with what was printed, or when another conversation in the guest got a prompt during the run, such as from an `agy -p` that the agent ran.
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

    // spec(MODE under Antigravity): In a headless Antigravity run, a tool call that needs approval is denied, and the run exits 0 with no answer.
    #[test]
    fn what_the_model_says_to_a_denial_is_no_answer() {
        let reason = r#"permission check failed for command \"true\": user denied permission"#;
        let denied = format!(r#"{{"status":"ERROR","error":"{reason} to run command"}}"#);
        let canceled = RAN.replace("DONE", "CANCELED");
        for denial in [&denied, &canceled] {
            let brain = Brain::new("denied");
            let run = brain.before_run();
            brain.add("a", &[PROMPT, LOOKS, denial, ANSWERS]);
            assert_eq!(unprinted(&run, ""), "First I look.\n", "{denial}");
            // The next prompt starts a turn of its own.
            brain.add("a", &[PROMPT, ANSWERS]);
            assert_eq!(unprinted(&run, ""), ANSWER, "{denial}");
        }
        // After a rule in the settings denies a call, the turn goes on.
        let rule = denied.replace("user denied permission", "Permission denied");
        let brain = Brain::new("denied");
        let run = brain.before_run();
        brain.add("a", &[PROMPT, &rule, ANSWERS]);
        assert_eq!(unprinted(&run, ""), ANSWER);
    }

    #[test]
    fn a_response_has_none_of_its_thoughts() {
        // What Antigravity 1.5.30 printed for each.
        for (text, printed) in [
            ("<thought>plan</thought>Answer", "Answer\n"),
            (
                "A <thought>b</thought> C <thought>d</thought> E",
                "A  C  E\n",
            ),
            ("A <thought>open", "A \n"),
            ("<thought>only</thought>", ""),
            ("<thought>only</thought>  ", "  \n"),
            ("A </thought> B", "A </thought> B\n"),
            (
                "<thought>a<thought>b</thought>c</thought>d",
                "c</thought>d\n",
            ),
        ] {
            let brain = Brain::new("thoughts");
            let run = brain.before_run();
            brain.add("a", &[PROMPT, &LOOKS.replace("First I look.", text)]);
            assert_eq!(unprinted(&run, ""), printed, "{text}");
        }
    }

    #[test]
    fn only_a_response_that_is_done_and_has_text_counts() {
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

    // spec(Run under Antigravity): When `ap` can't read that transcript, or another that the run added to, such as when a `-read` rule covers it (see [PERMISSIONS](#permissions)), `ap run` prints nothing more, and says on standard error that the answer may be cut short, even if it is whole.
    #[test]
    fn a_transcript_that_cannot_be_read_says_so() {
        let brain = Brain::new("unread");
        brain.add("old", &[PROMPT, LOOKS]);
        let run = brain.before_run();
        let deny = |path: &Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        // One that the run added nothing to doesn't matter.
        deny(&brain.path("old"), 0o000);
        assert_eq!(unprinted(&run, ""), "");
        // One of these could have the run's prompt, so neither tells.
        brain.add("a", &[PROMPT, LOOKS]);
        brain.add("b", &[PROMPT, ANSWERS]);
        deny(&brain.path("b"), 0o000);
        let says = format!(
            "the answer may be cut short, because Antigravity's transcript in {} can't be read: Permission denied (os error 13)",
            brain.0.display()
        );
        assert_eq!(run.unprinted(b""), Err(says.clone()));
        // A rule for the directory denies its listing.
        deny(&brain.path("b"), 0o600);
        deny(&brain.0, 0o300);
        assert_eq!(run.unprinted(b""), Err(says));
    }
}

//! `SEAL`: what `ap build` seals, to whom, and when it seals it again.

use std::fs::File;
use std::io::{Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;

use ::seal::{PrivateKey, open_with_key, open_with_passphrase};

use super::*;
use crate::modes::modes;

/// The `seal` crate's test keys, which nothing trusts.
const ED25519: &str = include_str!("../../../seal/tests/keys/ed25519");
const ED25519_PUB: &str = include_str!("../../../seal/tests/keys/ed25519.pub");
const RSA: &str = include_str!("../../../seal/tests/keys/rsa");
const RSA_PUB: &str = include_str!("../../../seal/tests/keys/rsa.pub");
const RSA_1024_PUB: &str = include_str!("../../../seal/tests/keys/rsa_1024.pub");
const ECDSA_PUB: &str = include_str!("../../../seal/tests/keys/ecdsa.pub");

const VALUE: &str = "tok-5f1c-the-sealed-value";
const ONE: &str = "AGENT claude:2.1.3\nOS minimal\nSEAL TOKEN @example.com\nNETWORK +\n";
const TWO: &str = "AGENT claude:2.1.3\nOS minimal\nSEAL TOKEN @example.com\nSEAL OTHER visible\n\
                   NETWORK +\n";

impl Scratch {
    /// Writes `~/.config/ap/recipients`.
    fn recipients(&self, text: &str) -> PathBuf {
        let path = self.home.join(".config/ap/recipients");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    /// Runs `ap` with no terminal, and with `env` holding secrets.
    fn sealing(&self, dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut command = self.command(dir, args, &[], "");
        command.envs(env.iter().copied()).stdin(Stdio::null());
        command.output().unwrap()
    }

    /// Runs `ap` on a new terminal. Once it shows each prompt of `typed`, it
    /// gets the answer. Returns its status, and all that the terminal showed.
    fn typing(
        &self,
        dir: &Path,
        args: &[&str],
        env: &[(&str, &str)],
        typed: &[(&str, &str)],
    ) -> (Option<i32>, String) {
        let (mut master, slave) = terminal::terminal();
        let mut command = self.command(dir, args, &[], "");
        command
            .envs(env.iter().copied())
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave.try_clone().unwrap());
        let mut child = command.spawn().unwrap();
        // The child holds the only copies of the other end now, so reading
        // ends when it exits.
        drop((command, slave));
        let mut screen = String::new();
        for (prompt, answer) in typed {
            let from = screen.len();
            while !screen[from..].contains(prompt) {
                assert!(read_more(&mut master, &mut screen), "{prompt}: {screen}");
            }
            master.write_all(answer.as_bytes()).unwrap();
        }
        while read_more(&mut master, &mut screen) {}
        (child.wait().unwrap().code(), screen)
    }

    /// The ciphertext of each of the agent's seals.
    fn ciphertexts(&self, name: &str) -> Vec<Vec<u8>> {
        let layers = Layers::new(self.store());
        (self.agent(name).sealed.iter())
            .map(|sealed| layers.get(&sealed.layer.digest).unwrap())
            .collect()
    }

    fn image_digest(&self, name: &str) -> String {
        ap::store::image_digest(&self.agent(name)).unwrap()
    }
}

/// Adds what the terminal shows next to `screen`, or returns `false` once
/// nothing has it open.
fn read_more(master: &mut File, screen: &mut String) -> bool {
    let mut buffer = [0; 4096];
    // Linux reports the other end closing as an error, and a read that began
    // before the last output can return it first. A second read returns the
    // rest.
    let count = (master.read(&mut buffer))
        .or_else(|_| master.read(&mut buffer))
        .unwrap_or(0);
    screen.push_str(&String::from_utf8_lossy(&buffer[..count]));
    count != 0
}

/// What `private` opens `sealed` to.
fn opened(sealed: &[u8], private: &str) -> String {
    let key = PrivateKey::parse(private, None).unwrap();
    String::from_utf8(open_with_key(sealed, &key).unwrap()).unwrap()
}

/// What `passphrase` opens `sealed` to, if it does.
fn opened_by(sealed: &[u8], passphrase: &str) -> Option<String> {
    let value = open_with_passphrase(sealed, passphrase).ok()?;
    Some(String::from_utf8(value).unwrap())
}

#[track_caller]
fn succeeded(output: &Output) -> String {
    assert_eq!(output.status.code(), Some(0), "{}", stderr(output));
    stdout(output)
}

/// Fails the test unless the build failed with one line that holds each of
/// `says`, and built nothing.
#[track_caller]
fn refused(scratch: &Scratch, output: &Output, says: &[&str]) {
    let message = stderr(output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert_eq!(message.lines().count(), 1, "{message}");
    for says in says {
        assert!(message.contains(says), "{says}: {message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

const FIRST: &str = "Passphrase to seal with: ";
const AGAIN: &str = "The same passphrase again: ";

// spec(SEAL): `SEAL` encrypts a credential into the image, for handing a working agent to someone.
// spec(Overview): | Build | [`AGENT`](#agent), [`OS`](#os), [`PROMPT`](#prompt), [`MODEL`](#model), [`EFFORT`](#effort), [`MODE`](#mode), [`COMPRESSION`](#compression) | [`SYSTEM`](#system), [`ADD`](#add), [`REPO`](#repo), [`PLUGIN`](#plugin), [`SKILL`](#skill), [`MCP`](#mcp), [`SEAL`](#seal) |
// spec(SEAL): `ap build` reads the value from the same places a run reads a `SECRET`'s, encrypts it with [age](https://age-encryption.org), and stores the ciphertext in its own layer.
// spec(SEAL): The recipients are the SSH public keys in `~/.config/ap/recipients`, one per line.
#[test]
fn each_value_is_sealed_to_every_recipient_in_a_layer_of_its_own() {
    let scratch = Scratch::new("seal-keys");
    scratch.recipients(&format!("{ED25519_PUB}{RSA_PUB}"));
    let dir = scratch.project("notes", TWO);
    // One from the environment, and one from the command that is kept for it.
    let kept = format!("printf '{VALUE}-kept\\n'");
    succeeded(&scratch.sealing(&dir, &["secret", "set", "OTHER", "--command", &kept], &[]));
    let out = succeeded(&scratch.sealing(&dir, &["build"], &[("TOKEN", VALUE)]));
    assert!(out.contains("built SEAL TOKEN @example.com\n"), "{out}");
    assert!(out.contains("built SEAL OTHER visible\n"), "{out}");

    let sealed = scratch.ciphertexts("notes");
    assert_eq!(sealed.len(), 2);
    for (sealed, value) in sealed.iter().zip([VALUE, &format!("{VALUE}-kept")]) {
        assert!(sealed.starts_with(b"age-encryption.org/v1\n"));
        for private in [ED25519, RSA] {
            assert_eq!(opened(sealed, private), value);
        }
    }
    // `ap inspect` shows the layers, and a guest gets none of them.
    let agent = scratch.agent("notes");
    let shown = succeeded(&scratch.sealing(&dir, &["inspect", "notes"], &[]));
    for sealed in &agent.sealed {
        assert!(shown.contains(&sealed.layer.digest), "{shown}");
        assert!((agent.layers.iter()).all(|layer| layer.digest != sealed.layer.digest));
    }
}

// spec(SEAL): A rebuild reuses the stored ciphertext while the value and the recipients are unchanged, checked against a keyed hash that `ap` keeps on the host, so the layer stays cached.
// spec(SEAL): The layer is keyed by the ciphertext, never by the plaintext.
#[test]
fn a_rebuild_seals_again_only_what_changed() {
    let scratch = Scratch::new("seal-again");
    scratch.recipients(&format!("{ED25519_PUB}{RSA_PUB}"));
    let dir = scratch.project("notes", TWO);
    // Both have one value, and a ciphertext each.
    let both = [("TOKEN", VALUE), ("OTHER", VALUE)];
    succeeded(&scratch.sealing(&dir, &["build"], &both));
    let first = scratch.agent("notes");
    let (sealed, digest) = (scratch.ciphertexts("notes"), scratch.image_digest("notes"));
    assert_ne!(sealed[0], sealed[1]);

    let unchanged = |what: &str| {
        let out = succeeded(&scratch.sealing(&dir, &["build"], &both));
        assert_eq!(scratch.ciphertexts("notes"), sealed, "{what}");
        assert_eq!(scratch.image_digest("notes"), digest, "{what}");
        out
    };
    let out = unchanged("nothing changed");
    let statuses = layer_lines(&out);
    assert!(statuses.iter().all(|(status, _)| status == "hit"), "{out}");
    assert_eq!(scratch.agent("notes"), first);
    // The same keys in another order, twice, and with other comments.
    let key = ED25519_PUB.rsplit_once(' ').unwrap().0;
    scratch.recipients(&format!("# mine\n{RSA_PUB}{key} moved\n\n{ED25519_PUB}"));
    unchanged("the same recipients");
    // Another level stores the same ciphertext again. It is part of what the
    // agent declares, so the image's digest isn't compared.
    scratch.write_agentfile(&dir, &format!("{TWO}COMPRESSION 9\n"));
    succeeded(&scratch.sealing(&dir, &["build"], &both));
    assert_eq!(scratch.ciphertexts("notes"), sealed);
    scratch.write_agentfile(&dir, TWO);
    unchanged("the level");

    // Another value, which seals that one alone.
    let changed = [("TOKEN", "tok-changed"), ("OTHER", VALUE)];
    succeeded(&scratch.sealing(&dir, &["build"], &changed));
    let now = scratch.ciphertexts("notes");
    assert_eq!(opened(&now[0], ED25519), "tok-changed");
    assert_eq!(now[1], sealed[1]);
    assert_ne!(scratch.image_digest("notes"), digest);
    // The layer that the first build made is gone, and no key finds it.
    let keys = |agent: &Agent| agent.sealed[0].layer.key.clone();
    assert_ne!(keys(&scratch.agent("notes")), keys(&first));
    assert_eq!(scratch.agents().layer(&keys(&first)).unwrap(), None);

    // Fewer recipients, which seals each of them.
    scratch.recipients(RSA_PUB);
    succeeded(&scratch.sealing(&dir, &["build"], &changed));
    let fewer = scratch.ciphertexts("notes");
    assert!((fewer.iter().zip(&now)).all(|(fewer, now)| fewer != now));
    let removed = PrivateKey::parse(ED25519, None).unwrap();
    assert!(open_with_key(&fewer[0], &removed).is_err());
    assert_eq!(opened(&fewer[0], RSA), "tok-changed");
}

/// The hash's key is random, yours alone, and in no layer, and a store that
/// lost it seals again.
#[test]
fn the_key_of_the_hash_is_random_and_yours_alone() {
    let scratch = Scratch::new("seal-hash-key");
    scratch.recipients(ED25519_PUB);
    let dir = scratch.project("notes", ONE);
    let path = scratch.store().join("seal-key");
    let build = || {
        succeeded(&scratch.sealing(&dir, &["build"], &[("TOKEN", VALUE)]));
        let hash = scratch.agent("notes").sealed[0].hash.clone();
        (fs::read(&path).unwrap(), hash, scratch.ciphertexts("notes"))
    };
    let (key, hash, sealed) = build();
    assert_eq!(key.len(), 32);
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    for (name, bytes) in stored(&scratch) {
        if name != path {
            assert!(!contains(&bytes, &key), "{}", name.display());
        }
    }
    // One that a killed build left short is as good as none.
    fs::write(&path, &key[..7]).unwrap();
    let (other, rehashed, resealed) = build();
    assert_eq!(other.len(), 32);
    assert_ne!(other, key);
    assert_ne!(rehashed, hash);
    assert_ne!(resealed, sealed);
}

// spec(Grants): | Secrets, their bound hosts, and their visibility | `SECRET`, `SEAL`, `AUTH key`, `AUTH token` |
// spec(SEAL): `ap build` reads no value, and runs no command that `ap secret` keeps, before you approve its `SEAL`.
#[test]
fn nothing_reads_a_value_before_you_approve() {
    let scratch = Scratch::new("seal-approval");
    let dir = scratch.project("notes", ONE);
    let marker = scratch.root.join("ran");
    let kept = format!("touch {}; printf {VALUE}", marker.display());
    succeeded(&scratch.sealing(&dir, &["secret", "set", "TOKEN", "--command", &kept], &[]));
    // A recipients file that fails the build says so only after that too.
    scratch.recipients("not a key\n");

    let asked = scratch
        .ap_command(&dir)
        .arg("build")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let message = stderr(&asked);
    assert_eq!(asked.status.code(), Some(1), "{message}");
    assert!(
        message.contains("\n  SEAL TOKEN @example.com\n"),
        "{message}"
    );
    assert!(!message.contains("recipients"), "{message}");
    assert!(!marker.exists());

    scratch.recipients(ED25519_PUB);
    succeeded(&scratch.sealing(&dir, &["build"], &[]));
    assert!(marker.exists());
    assert_eq!(opened(&scratch.ciphertexts("notes")[0], ED25519), VALUE);
}

// spec(SEAL): A `SEAL` whose value is missing fails the build, and the error names the secret.
#[test]
fn a_missing_value_fails_the_build() {
    let scratch = Scratch::new("seal-missing");
    scratch.recipients(ED25519_PUB);
    let dir = scratch.project("notes", TWO);
    let output = scratch.sealing(&dir, &["build"], &[("TOKEN", VALUE)]);
    refused(&scratch, &output, &["Agentfile:4: ", "`SEAL OTHER`"]);
    succeeded(&scratch.sealing(
        &dir,
        &["secret", "set", "OTHER", "--command", "exit 3"],
        &[],
    ));
    let output = scratch.sealing(&dir, &["build"], &[("TOKEN", VALUE)]);
    refused(
        &scratch,
        &output,
        &["Agentfile:4: ", "`SEAL OTHER`", "status 3"],
    );
}

// spec(SEAL): In the recipients file, blank lines and lines that start with `#` are skipped.
// spec(SEAL): Any other line that isn't a key that works fails the build, and the error names the file and the line.
// spec(SEAL): So does a file with no key, whose error names the file.
#[test]
fn a_recipient_that_does_not_work_fails_the_build() {
    let scratch = Scratch::new("seal-recipients");
    let dir = scratch.project("notes", ONE);
    let build = || scratch.sealing(&dir, &["build"], &[("TOKEN", VALUE)]);
    for (text, says) in [
        (format!("# mine\n\n{ED25519_PUB}nonsense\n"), ":4: "),
        (format!("{ECDSA_PUB}{ED25519_PUB}"), ":1: "),
        (format!("{ED25519_PUB}{RSA_1024_PUB}"), ":2: "),
        (format!("{ED25519_PUB} # indented\n"), ":2: "),
        (String::new(), " has no key"),
        (format!("# {ED25519_PUB}\n  \n"), " has no key"),
    ] {
        let path = scratch.recipients(&text);
        let says = format!("{}{says}", path.display());
        refused(&scratch, &build(), &[&says]);
    }
    // A private key that is there by mistake isn't shown.
    scratch.recipients(ED25519);
    let output = build();
    refused(&scratch, &output, &[":1: "]);
    let secret = ED25519.lines().nth(1).unwrap();
    assert!(!stderr(&output).contains(secret));
    // One that can't be read isn't taken for none.
    let path = scratch.recipients("");
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    refused(&scratch, &build(), &["recipients"]);
    fs::remove_dir(&path).unwrap();

    scratch.recipients(&format!("# mine\n\n \t\r\n{ED25519_PUB}"));
    succeeded(&build());
}

// spec(SEAL): Without that file, `ap build` asks for a passphrase, and fails if there is no terminal to ask on.
// spec(SEAL): `ap build` asks for the passphrase twice, never shows it, and fails if it is empty or the two differ.
#[test]
fn a_passphrase_is_asked_for_twice_and_never_shown() {
    let scratch = Scratch::new("seal-passphrase");
    let dir = scratch.project("notes", ONE);
    let env = [("TOKEN", VALUE)];
    let output = scratch.sealing(&dir, &["build"], &env);
    refused(
        &scratch,
        &output,
        &["Agentfile:3: ", "no terminal", "recipients"],
    );
    for (typed, says) in [
        (&[(FIRST, "\r")][..], "empty"),
        (&[(FIRST, "\u{3}")][..], "you gave none"),
        (&[(FIRST, "hunter-1"), ("", "\u{4}")][..], "you gave none"),
        (
            &[(FIRST, "hunter-1\r"), (AGAIN, "hunter-3\r")][..],
            "differ",
        ),
    ] {
        let (code, screen) = scratch.typing(&dir, &["build"], &env, typed);
        assert_eq!(code, Some(1), "{screen}");
        assert!(screen.contains(says), "{says}: {screen}");
        assert!(!screen.contains("hunter"), "{screen}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    // Backspace takes back a whole character, and Ctrl-U the line.
    let typed = [
        (FIRST, "wrong\u{15}hunter-é\u{7f}2\r"),
        (AGAIN, "hunter-2\r"),
    ];
    let (code, screen) = scratch.typing(&dir, &["build"], &env, &typed);
    assert_eq!(code, Some(0), "{screen}");
    assert!(screen.contains("built SEAL TOKEN @example.com"), "{screen}");
    for typed in ["hunter", "wrong", "-2"] {
        assert!(!screen.contains(typed), "{typed}: {screen}");
    }
    let sealed = &scratch.ciphertexts("notes")[0];
    assert_eq!(opened_by(sealed, "hunter-2").as_deref(), Some(VALUE));
}

// spec(SEAL): A signal that ends `ap build` while it asks leaves your terminal's modes as they were.
#[test]
fn a_signal_at_the_passphrase_prompt_puts_the_terminal_back() {
    let scratch = Scratch::new("seal-signal");
    let dir = scratch.project("notes", ONE);
    let (mut master, slave) = terminal::terminal();
    let before = modes(slave.as_fd());
    let mut command = scratch.command(&dir, &["build"], &[], "");
    command
        .env("TOKEN", VALUE)
        .stdin(slave.try_clone().unwrap())
        .stderr(slave.try_clone().unwrap());
    let mut child = command.spawn().unwrap();
    drop(command);
    let build = child.id() as libc::pid_t;
    // It holds the build's end open until it has read the modes there, so the
    // end closing resets nothing. A build that ends early closes it too, and
    // then no read below waits.
    let ended = std::thread::spawn(move || {
        let status = child.wait().unwrap();
        (status.signal(), modes(slave.as_fd()))
    });
    let mut screen = String::new();
    while !screen.contains(FIRST) {
        assert!(read_more(&mut master, &mut screen), "{screen}");
    }
    assert_ne!(modes(master.as_fd()), before);
    // SAFETY: the build waits at its prompt, so its process id is its own.
    assert_eq!(unsafe { libc::kill(build, libc::SIGTERM) }, 0, "{screen}");
    assert_eq!(ended.join().unwrap(), (Some(libc::SIGTERM), before));
}

/// On macOS, a terminal that goes from raw back to canonical mode has `PENDIN`
/// set until something reads it. Nothing reads this one, so it stays set. A
/// signal that ends `ap build` before its blocked read wakes does the same.
#[test]
fn a_terminal_put_back_from_raw_has_the_modes_it_had() {
    let (_master, slave) = terminal::terminal();
    let before = modes(slave.as_fd());
    let fd = slave.as_raw_fd();
    let mut saved = MaybeUninit::uninit();
    // SAFETY: `tcgetattr` fills the whole struct when it returns 0, and the
    // other calls take a valid one.
    unsafe {
        assert_eq!(libc::tcgetattr(fd, saved.as_mut_ptr()), 0);
        let saved = saved.assume_init();
        let mut raw = saved;
        libc::cfmakeraw(&mut raw);
        assert_eq!(libc::tcsetattr(fd, libc::TCSANOW, &raw), 0);
        assert_ne!(modes(slave.as_fd()), before);
        assert_eq!(libc::tcsetattr(fd, libc::TCSANOW, &saved), 0);
    }
    assert_eq!(modes(slave.as_fd()), before);
}

// spec(SEAL): One passphrase seals every `SEAL` of an image, so a build that seals one again asks for it, and seals each of them again.
// spec(SEAL): A rebuild that seals nothing asks for no passphrase, so it needs no terminal.
// spec(SEAL): `ap update` seals each value again, which is how you change the passphrase.
#[test]
fn one_passphrase_opens_every_value_of_an_image() {
    let scratch = Scratch::new("seal-one-passphrase");
    let dir = scratch.project("notes", TWO);
    let twice = |passphrase| [(FIRST, passphrase), (AGAIN, passphrase)];
    let env = [("TOKEN", "a"), ("OTHER", "b")];
    let all = |passphrase: &str| -> Vec<Option<String>> {
        (scratch.ciphertexts("notes").iter())
            .map(|sealed| opened_by(sealed, passphrase))
            .collect()
    };
    let (code, screen) = scratch.typing(&dir, &["build"], &env, &twice("first\r"));
    assert_eq!(code, Some(0), "{screen}");
    assert_eq!(screen.matches(FIRST).count(), 1, "{screen}");
    assert_eq!(all("first"), [Some("a".to_owned()), Some("b".to_owned())]);

    let digest = scratch.image_digest("notes");
    let out = succeeded(&scratch.sealing(&dir, &["build"], &env));
    let statuses = layer_lines(&out);
    assert!(statuses.iter().all(|(status, _)| status == "hit"), "{out}");
    assert_eq!(scratch.image_digest("notes"), digest);

    let env = [("TOKEN", "a"), ("OTHER", "c")];
    let output = scratch.sealing(&dir, &["build"], &env);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("no terminal"));
    assert_eq!(scratch.image_digest("notes"), digest);
    let (code, screen) = scratch.typing(&dir, &["build"], &env, &twice("second\r"));
    assert_eq!(code, Some(0), "{screen}");
    assert_eq!(all("second"), [Some("a".to_owned()), Some("c".to_owned())]);

    let (code, screen) = scratch.typing(&dir, &["update"], &env, &twice("third\r"));
    assert_eq!(code, Some(0), "{screen}");
    assert_eq!(all("third"), [Some("a".to_owned()), Some("c".to_owned())]);
}

/// Each file under the scratch's home, and each layer as it was before it was
/// compressed.
fn stored(scratch: &Scratch) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for path in snapshot(&scratch.home).into_keys() {
        if path.is_file() {
            found.push((path.clone(), fs::read(&path).unwrap()));
        }
    }
    let agent = scratch.agent("notes");
    let layers = Layers::new(scratch.store());
    for layer in agent.stored_layers() {
        // The tests' OS layer is a stand-in that can't be read.
        if let Ok(bytes) = layers.get(&layer.digest) {
            found.push((PathBuf::from(&layer.instruction), bytes));
        }
    }
    found
}

fn contains(bytes: &[u8], part: &[u8]) -> bool {
    bytes.windows(part.len()).any(|window| window == part)
}

#[test]
fn neither_the_value_nor_the_passphrase_is_kept_or_printed() {
    let scratch = Scratch::new("seal-search");
    let passphrase = "correct-horse-battery";
    let dir = scratch.project("notes", ONE);
    let env = [("TOKEN", VALUE)];
    let typed = format!("{passphrase}\r");
    let typed = [(FIRST, &*typed), (AGAIN, &*typed)];
    let (code, screen) = scratch.typing(&dir, &["build"], &env, &typed);
    assert_eq!(code, Some(0), "{screen}");
    let again = scratch.sealing(&dir, &["build"], &env);
    succeeded(&again);

    let mut searched = stored(&scratch);
    assert!(
        searched
            .iter()
            .any(|(name, _)| name.starts_with("SEAL TOKEN @example.com"))
    );
    assert!(
        searched
            .iter()
            .any(|(name, _)| name.ends_with("agents/notes"))
    );
    let lock = dir.join("Agentfile.lock");
    searched.push((lock.clone(), fs::read(&lock).unwrap()));
    searched.push((PathBuf::from("the terminal"), screen.into_bytes()));
    searched.push((PathBuf::from("standard output"), again.stdout));
    searched.push((PathBuf::from("standard error"), again.stderr));
    // Nor is a hash of the value that no key protects.
    let unkeyed = store::sha256(VALUE.as_bytes());
    for (name, bytes) in &searched {
        for secret in [VALUE, passphrase, &unkeyed] {
            assert!(!contains(bytes, secret.as_bytes()), "{}", name.display());
        }
    }
}

#[test]
fn a_run_of_an_agent_with_a_seal_fails_before_its_vm_starts() {
    let scratch = Scratch::new("seal-run");
    scratch.recipients(ED25519_PUB);
    let dir = scratch.project("notes", ONE);
    let env = [("TOKEN", VALUE)];
    succeeded(&scratch.sealing(&dir, &["build"], &env));
    let output = scratch.sealing(&dir, &["run", "notes"], &env);
    assert_eq!(output.status.code(), Some(125));
    let message = stderr(&output);
    assert_eq!(
        message,
        "ap: agent notes can't run: opening `SEAL TOKEN` is not built yet\n"
    );
    let runs = store::Runs::new(scratch.store()).list().unwrap();
    assert!(runs.runs.is_empty());
}

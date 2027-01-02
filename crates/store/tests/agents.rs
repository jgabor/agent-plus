//! The store keeps each built agent under its name: the directory it was built
//! from, its layers in order, and what its Agentfile declared. Removing or
//! rebuilding an agent frees the layers no other agent uses.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use store::{
    Agent, Agents, DEFAULT_EDITION, Declared, Kind, Layer, Layers, Repositories, Sealed,
    Unreadable, sha256, state, valid_name,
};

/// A fresh directory for one test, with `HOME` and the store root inside it.
fn store_root(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("agents")
        .join(test);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("home")).unwrap();
    dir.join("home/.local/share/ap")
}

fn declared(name: &str, arguments: &[&str]) -> Declared {
    Declared {
        name: name.to_string(),
        arguments: arguments.iter().map(|a| a.to_string()).collect(),
    }
}

/// Puts each layer's bytes in the store, and returns them as an agent's
/// layers, keyed by `key <bytes>`.
fn layers(root: &Path, contents: &[&str]) -> Vec<Layer> {
    let store = Layers::new(root);
    contents
        .iter()
        .map(|content| Layer {
            key: format!("key {content}"),
            digest: store.put(content.as_bytes(), 3).unwrap(),
            instruction: format!("ADD ./{content}"),
        })
        .collect()
}

fn agent(name: &str, directory: &str, layers: Vec<Layer>) -> Agent {
    Agent {
        name: name.to_string(),
        edition: DEFAULT_EDITION,
        directory: directory.to_string(),
        directory_id: None,
        agentfile: format!("{directory}/Agentfile"),
        layers,
        sealed: Vec::new(),
        kinds: Vec::new(),
        declared: vec![declared("AGENT", &["claude"])],
    }
}

fn has_layer(root: &Path, digest: &str) -> bool {
    match Layers::new(root).get(digest) {
        Ok(_) => true,
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(error) => panic!("{error}"),
    }
}

// spec(Build): A name is 1 to 63 lowercase letters, digits, and `-`, starting and ending with a letter or digit, so it is safe in git branch names (see [SHARE](#share)).
#[test]
fn a_name_is_lowercase_letters_digits_and_dashes() {
    let longest = "a".repeat(63);
    for name in ["a", "7", "my-agent", "a1-b2", "x--y", longest.as_str()] {
        assert!(valid_name(name), "{name:?} is a name");
    }
    let too_long = "a".repeat(64);
    for name in [
        "",
        too_long.as_str(),
        "-a",
        "a-",
        "-",
        "Agent",
        "my_agent",
        "my.agent",
        "my agent",
        "é",
        ".a",
        "a/b",
    ] {
        assert!(!valid_name(name), "{name:?} isn't a name");
    }
}

#[test]
fn recording_an_agent_with_a_bad_name_is_refused() {
    let root = store_root("bad-name");
    let agents = Agents::new(&root);

    for name in ["", "Agent", "-a", "../a", ".lock"] {
        let error = agents
            .record(&agent(name, "/work/a", Vec::new()), false)
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput, "{name:?}");
    }
    assert!(agents.list().unwrap().agents.is_empty());
}

#[test]
fn a_recorded_agent_reads_back_the_same() {
    let root = store_root("round-trip");
    let agents = Agents::new(&root);
    let mut recorded = agent(
        "notes",
        "/home/me/my notes \"draft\"\n\\ \u{202e}",
        layers(&root, &["one", "two", "three"]),
    );
    recorded.kinds = vec![
        Kind {
            source: "./a b".to_string(),
            directory: true,
        },
        Kind {
            source: "~/notes.md".to_string(),
            directory: false,
        },
    ];
    recorded.declared = vec![
        declared("AGENT", &["claude"]),
        declared("ENV", &["GREETING=\"hello, $USER\""]),
        declared("SHARE", &["./a b", "/work", "rw"]),
        declared("PORT", &[""]),
        declared("NETWORK", &[]),
    ];

    agents.record(&recorded, false).unwrap();

    assert_eq!(agents.get("notes").unwrap(), Some(recorded.clone()));
    assert_eq!(agents.list().unwrap().agents, vec![recorded]);
    assert_eq!(agents.get("other").unwrap(), None);
}

#[test]
fn a_record_is_written_in_the_agentfile_line_syntax() {
    let root = store_root("syntax");
    let agents = Agents::new(&root);
    let mut recorded = agent("notes", "/home/me/my notes", Vec::new());
    recorded.directory_id = Some("7:1798572471.5".to_string());
    recorded.layers = vec![Layer {
        key: "key src".to_string(),
        digest: Layers::new(&root).put(b"src", 3).unwrap(),
        instruction: "ADD ./src /work".to_string(),
    }];
    let hash = "e".repeat(64);
    recorded.sealed = vec![Sealed {
        layer: Layer {
            key: "key sealed".to_string(),
            digest: Layers::new(&root).put(b"sealed", 3).unwrap(),
            instruction: "SEAL TOKEN visible".to_string(),
        },
        hash: hash.clone(),
    }];
    recorded.kinds = vec![Kind {
        source: "./out".to_string(),
        directory: true,
    }];
    recorded.declared = vec![
        declared("AGENT", &["claude"]),
        declared("SHARE", &["./out", "/work/out", "rw"]),
        declared("ENV", &["TAB=a\tb"]),
    ];

    agents.record(&recorded, false).unwrap();

    let digest = &recorded.layers[0].digest;
    let sealed = &recorded.sealed[0].layer.digest;
    assert_eq!(
        fs::read_to_string(root.join("agents/notes")).unwrap(),
        format!(
            "EDITION 1\n\
             DIRECTORY \"/home/me/my notes\" 7:1798572471.5\n\
             AGENTFILE \"/home/me/my notes/Agentfile\"\n\
             LAYER \"key src\" {digest} \"ADD ./src /work\"\n\
             SEALED \"key sealed\" {sealed} \"SEAL TOKEN visible\" {hash}\n\
             KIND ./out directory\n\
             AGENT claude\n\
             SHARE ./out /work/out rw\n\
             ENV TAB=a\\u{{9}}b\n"
        )
    );
    assert_eq!(agents.get("notes").unwrap(), Some(recorded));
}

#[test]
fn a_record_that_is_not_in_the_syntax_is_an_error() {
    let root = store_root("corrupt");
    let agents = Agents::new(&root);
    agents
        .record(&agent("notes", "/work/notes", Vec::new()), false)
        .unwrap();
    let path = root.join("agents/notes");

    // A record that is right until its last line.
    let head = "DIRECTORY /work/notes\nAGENTFILE /work/notes/Agentfile\n";
    let digest = "0".repeat(64);
    for text in [
        format!("{head}AGENT \"claude\n"),
        format!("{head}LAYER key\n"),
        format!("{head}LAYER key not-a-digest ADD\n"),
        format!("{head}LAYER key {digest}\n"),
        format!("{head}LAYER key {digest} \"\"\n"),
        format!("{head}LAYER key {digest} ADD x\n"),
        format!("{head}SEALED key {digest} \"SEAL X visible\"\n"),
        format!("{head}SEALED key {digest} \"SEAL X visible\" not-a-hash\n"),
        format!("{head}SEALED \"\" {digest} \"SEAL X visible\" {digest}\n"),
        format!("{head}BOGUS word\n"),
        format!("{head}KIND ./out\n"),
        format!("{head}KIND ./out folder\n"),
        format!("{head}ENV \\x\n"),
        format!("{head}SYSTEM hello\n"),
        format!("{head}SYSTEM\n"),
        format!("{head}PROMPT hello\n"),
        format!("{head}AGENTFILE /work/notes/Agentfile\n"),
        "AGENTFILE /work/notes/Agentfile\nAGENT claude\n".to_string(),
        "DIRECTORY /work/notes\nAGENT claude\n".to_string(),
        "DIRECTORY /work/notes\nAGENTFILE Agentfile\n".to_string(),
        "DIRECTORY /a\nDIRECTORY /b\n".to_string(),
        "DIRECTORY relative\n".to_string(),
        "DIRECTORY relative 7:1\n".to_string(),
        "DIRECTORY /work/notes \"\"\nAGENTFILE /work/notes/Agentfile\n".to_string(),
        "DIRECTORY /work/notes 7:1 7:1\nAGENTFILE /work/notes/Agentfile\n".to_string(),
    ] {
        fs::write(&path, &text).unwrap();
        let error = agents.get("notes").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData, "{text:?}");
        assert!(error.to_string().contains("notes"), "{error}");
        let listed = agents.list().unwrap();
        assert!(listed.agents.is_empty(), "{text:?}");
        assert_eq!(listed.unreadable.len(), 1, "{text:?}");
        assert_eq!(listed.unreadable[0].name, "notes", "{text:?}");
    }
}

#[test]
fn recording_a_declaration_that_is_not_an_instruction_is_refused() {
    let root = store_root("bad-declaration");
    let agents = Agents::new(&root);
    for name in [
        "EDITION",
        "DIRECTORY",
        "LAYER",
        "SEALED",
        "share",
        "BOGUS",
        "",
        "SYSTEM",
        "PROMPT",
    ] {
        let mut recorded = agent("notes", "/work/notes", Vec::new());
        recorded.declared = vec![declared(name, &["x"])];
        let error = agents.record(&recorded, false).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput, "{name:?}");
    }
    assert_eq!(agents.get("notes").unwrap(), None);

    // A record keeps that the agent has a prompt, and never its text.
    let mut recorded = agent("notes", "/work/notes", Vec::new());
    recorded.declared = vec![declared("PROMPT", &[])];
    agents.record(&recorded, false).unwrap();
    assert_eq!(agents.get("notes").unwrap(), Some(recorded));
}

#[test]
fn recording_an_agent_with_a_relative_directory_is_refused() {
    let root = store_root("relative");
    let agents = Agents::new(&root);
    for directory in ["", "work/notes", "./notes"] {
        let error = agents
            .record(&agent("notes", directory, Vec::new()), false)
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput, "{directory:?}");
    }
    for agentfile in ["", "Agentfile", "./notes/Agentfile"] {
        let mut recorded = agent("notes", "/work/notes", Vec::new());
        recorded.agentfile = agentfile.to_string();
        let error = agents.record(&recorded, false).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput, "{agentfile:?}");
    }
}

#[test]
fn recording_a_layer_with_a_bad_digest_or_an_empty_key_or_instruction_is_refused() {
    let root = store_root("bad-layer");
    let agents = Agents::new(&root);
    let digest = Layers::new(&root).put(b"x", 3).unwrap();
    for (key, digest, instruction) in [
        ("key", "abc".to_string(), "ADD ."),
        ("key", digest.to_uppercase(), "ADD ."),
        ("", digest.clone(), "ADD ."),
        ("key", digest.clone(), ""),
    ] {
        let layer = Layer {
            key: key.to_string(),
            digest,
            instruction: instruction.to_string(),
        };
        let error = agents
            .record(&agent("notes", "/work/notes", vec![layer]), false)
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
    }
}

#[test]
fn recording_a_layer_the_store_does_not_have_is_not_found() {
    let root = store_root("missing-layer");
    let agents = Agents::new(&root);
    let layer = Layer {
        key: "key".to_string(),
        digest: "0".repeat(64),
        instruction: "ADD .".to_string(),
    };

    let error = agents
        .record(&agent("notes", "/work/notes", vec![layer]), false)
        .unwrap_err();

    assert_eq!(error.kind(), ErrorKind::NotFound);
    assert_eq!(agents.get("notes").unwrap(), None);
}

/// A sealed layer is kept, found by its key, and freed as any other layer is,
/// and its hash is no part of the image.
#[test]
fn a_sealed_layer_is_kept_until_no_agent_has_it() {
    let root = store_root("sealed");
    let agents = Agents::new(&root);
    let sealed = |content: &str| Sealed {
        layer: layers(&root, &[content]).remove(0),
        hash: "e".repeat(64),
    };
    let mut first = agent("first", "/work/first", layers(&root, &["a"]));
    first.sealed = vec![sealed("token")];
    agents.record(&first, false).unwrap();
    let mut second = agent("second", "/work/second", layers(&root, &["a"]));
    second.sealed = vec![sealed("token")];
    second.sealed[0].hash = "f".repeat(64);
    agents.record(&second, false).unwrap();
    assert_eq!(first.image_text().unwrap(), second.image_text().unwrap());

    let digest = first.sealed[0].layer.digest.clone();
    assert!(first.image_text().unwrap().contains(&digest));
    assert_eq!(agents.layer("key token").unwrap(), Some(digest.clone()));
    assert!(agents.hold_layers("first", &[&digest]).unwrap().is_some());

    second.sealed = vec![sealed("other")];
    agents.record(&second, false).unwrap();
    assert!(has_layer(&root, &digest));
    agents.remove("first").unwrap();
    assert!(!has_layer(&root, &digest));

    second.sealed[0].layer.digest = digest;
    let error = agents.record(&second, false).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);
}

// spec(Build): The store remembers which directory each name was built from, and building a different directory under an existing name is an error.
#[test]
fn a_different_directory_under_an_existing_name_is_an_error() {
    let root = store_root("other-directory");
    let agents = Agents::new(&root);
    let first = agent("notes", "/work/notes", layers(&root, &["first"]));
    agents.record(&first, false).unwrap();

    let moved = agent("notes", "/work/moved", layers(&root, &["moved"]));
    let error = agents.record(&moved, false).unwrap_err();

    assert_eq!(error.kind(), ErrorKind::AlreadyExists);
    assert!(error.to_string().contains("/work/notes"), "{error}");
    assert_eq!(agents.get("notes").unwrap(), Some(first));
}

#[test]
fn rebuilding_the_same_directory_replaces_the_record() {
    let root = store_root("rebuild");
    let agents = Agents::new(&root);
    agents
        .record(&agent("notes", "/work/notes", layers(&root, &["a"])), false)
        .unwrap();

    let rebuilt = agent("notes", "/work/notes", layers(&root, &["b"]));
    agents.record(&rebuilt, false).unwrap();

    assert_eq!(agents.get("notes").unwrap(), Some(rebuilt));
}

#[test]
fn asking_to_replace_takes_over_the_name() {
    let root = store_root("replace");
    let agents = Agents::new(&root);
    agents
        .record(&agent("notes", "/work/notes", Vec::new()), false)
        .unwrap();

    let moved = agent("notes", "/work/moved", Vec::new());
    agents.record(&moved, true).unwrap();

    assert_eq!(agents.get("notes").unwrap(), Some(moved));
}

#[test]
fn agents_are_listed_by_name() {
    let root = store_root("list");
    let agents = Agents::new(&root);
    assert!(agents.list().unwrap().agents.is_empty());
    for name in ["zeta", "alpha", "mid-1"] {
        agents
            .record(&agent(name, &format!("/work/{name}"), Vec::new()), false)
            .unwrap();
    }

    let names: Vec<String> = agents
        .list()
        .unwrap()
        .agents
        .into_iter()
        .map(|a| a.name)
        .collect();

    assert_eq!(names, ["alpha", "mid-1", "zeta"]);
}

#[test]
fn removing_an_agent_frees_only_the_layers_no_other_agent_uses() {
    let root = store_root("remove");
    let agents = Agents::new(&root);
    let a = layers(&root, &["shared", "only a"]);
    let b = layers(&root, &["shared", "only b"]);
    agents
        .record(&agent("a", "/work/a", a.clone()), false)
        .unwrap();
    agents
        .record(&agent("b", "/work/b", b.clone()), false)
        .unwrap();

    assert!(agents.remove("a").unwrap());

    assert_eq!(agents.get("a").unwrap(), None);
    assert!(!has_layer(&root, &a[1].digest));
    assert!(has_layer(&root, &a[0].digest));
    assert!(has_layer(&root, &b[1].digest));

    assert!(agents.remove("b").unwrap());

    assert!(!has_layer(&root, &b[0].digest));
    assert!(!has_layer(&root, &b[1].digest));
    assert!(agents.list().unwrap().agents.is_empty());
}

#[test]
fn removing_an_agent_frees_the_copies_of_the_layers_it_frees() {
    let root = store_root("remove-copies");
    let agents = Agents::new(&root);
    let a = layers(&root, &["shared", "only a"]);
    let b = layers(&root, &["shared"]);
    agents
        .record(&agent("a", "/work/a", a.clone()), false)
        .unwrap();
    agents.record(&agent("b", "/work/b", b), false).unwrap();
    let store = Layers::new(&root);
    for layer in &a {
        store.open(&layer.digest).unwrap();
    }
    let copy = |layer: &Layer| root.join("plain-layers").join(&layer.digest);

    agents.remove("a").unwrap();

    assert!(copy(&a[0]).exists());
    assert!(!copy(&a[1]).exists());
}

#[test]
fn a_copy_made_while_its_layer_is_freed_is_freed_too() {
    let root = store_root("copy-race");
    let agents = Agents::new(&root);
    let store = Layers::new(&root);
    let content: Vec<u8> = (0..4u32 << 20).map(|i| (i * 7 % 251) as u8).collect();
    for round in 0..20 {
        let digest = store.put(&content, -7).unwrap();
        let layer = Layer {
            key: "key".to_string(),
            digest: digest.clone(),
            instruction: "ADD ./big".to_string(),
        };
        agents
            .record(&agent("a", "/work/a", vec![layer]), false)
            .unwrap();
        let opener = {
            let root = root.clone();
            let digest = digest.clone();
            thread::spawn(move || {
                // The layer may be gone before this opens it.
                let _ = Layers::new(&root).open(&digest);
            })
        };
        agents.remove("a").unwrap();
        opener.join().unwrap();

        let copy = root.join("plain-layers").join(&digest);
        assert!(!copy.exists(), "round {round} left a copy of a freed layer");
    }
}

#[test]
fn a_run_holds_the_layers_only_of_an_agent_still_in_the_store() {
    let root = store_root("hold-layers");
    let agents = Agents::new(&root);
    let a = layers(&root, &["shared", "only a"]);
    let b = layers(&root, &["shared"]);
    agents
        .record(&agent("a", "/work/a", a.clone()), false)
        .unwrap();
    agents.record(&agent("b", "/work/b", b), false).unwrap();
    let c = agent("c", "/work/c", layers(&root, &["shared", "only c"]));
    agents.record(&c, false).unwrap();
    let digests: Vec<&str> = a.iter().map(|layer| layer.digest.as_str()).collect();

    let held = agents.hold_layers("a", &digests).unwrap().unwrap();
    // Shared, so writers of the agent wait and its other runs don't.
    assert!(agents.try_lock("a").unwrap().is_none());
    assert!(agents.hold_layers("a", &digests).unwrap().is_some());
    // Writers of another agent don't wait, and free none of the run's layers.
    assert!(agents.remove("c").unwrap());
    assert!(!has_layer(&root, &c.layers[1].digest));
    assert!(a.iter().all(|layer| has_layer(&root, &layer.digest)));
    drop(held);
    // A writer holds it alone, and leaves no file.
    let writing = agents.lock("a").unwrap();
    assert!(agents.try_lock("a").unwrap().is_none());
    drop(writing);
    assert!(!root.join("agents/.a.lock").exists());
    assert!(agents.hold_layers("a", &["../../etc"]).unwrap().is_none());
    // An image with no local Agentfile has no record, only layers.
    let image = sha256(b"image");
    assert!(agents.hold_layers(&image, &digests).unwrap().is_some());
    assert!(agents.hold_layers(&image, &[&image]).unwrap().is_none());
    // A removal holds the lock on every agent until what it calls after has
    // returned.
    let every = || File::open(root.join("agents/.lock")).unwrap();
    let (removed, (), _) = agents
        .remove_then(&agents.lock("a").unwrap(), || {
            assert!(matches!(
                every().try_lock_shared(),
                Err(TryLockError::WouldBlock)
            ));
            Ok(())
        })
        .unwrap();
    assert!(removed);
    // The agent is gone, and so is one of its layers.
    assert!(agents.hold_layers("a", &digests).unwrap().is_none());
    // Nor does an agent that doesn't name one of them hold them.
    assert!(agents.hold_layers("b", &digests).unwrap().is_none());
    assert!(agents.hold_layers("b", &digests[..1]).unwrap().is_some());
}

/// No record names the layers of an image with no local Agentfile, so a run of
/// one that is starting keeps every layer, and holds up only the image's own
/// writers.
#[test]
fn a_starting_run_of_an_image_keeps_its_layers_and_holds_up_no_agent() {
    let root = store_root("hold-image");
    let agents = Agents::new(&root);
    let record = |name: &str, contents: &[&str]| {
        let agent = agent(name, &format!("/work/{name}"), layers(&root, contents));
        agents.record(&agent, false).unwrap();
        agent.layers
    };
    let a = record("a", &["shared", "only a"]);
    record("b", &["shared"]);
    let digests: Vec<&str> = a.iter().map(|layer| layer.digest.as_str()).collect();
    let image = sha256(b"image");

    let held = agents.hold_layers(&image, &digests).unwrap().unwrap();
    // The image's other runs don't wait, and neither do another image's.
    assert!(agents.hold_layers(&image, &digests).unwrap().is_some());
    let other = agents.try_lock(&sha256(b"other image")).unwrap();
    assert!(other.is_some());
    assert!(agents.try_lock(&image).unwrap().is_none());
    // This would hang if it waited for the run.
    assert!(agents.remove("a").unwrap());
    assert!(a.iter().all(|layer| has_layer(&root, &layer.digest)));

    // The run process needs only the lock that keeps the layers.
    let layers = held.layers.try_clone().unwrap();
    drop(held);
    assert!(agents.try_lock(&image).unwrap().is_some());
    record("b", &["shared", "more"]);
    assert!(has_layer(&root, digests[1]));

    drop(layers);
    record("b", &["shared"]);
    assert!(has_layer(&root, digests[0]));
    assert!(!has_layer(&root, digests[1]));
}

#[test]
fn keeping_an_agent_holds_the_lock_and_keeps_its_record_and_layers() {
    let root = store_root("keep-then");
    let agents = Agents::new(&root);
    let a = agent("a", "/work/a", layers(&root, &["a"]));
    agents.record(&a, false).unwrap();
    let lock = || File::open(root.join("agents/.lock")).unwrap();

    let kept = agents.keep_then(&agents.lock("a").unwrap(), || {
        assert!(matches!(
            lock().try_lock_shared(),
            Err(TryLockError::WouldBlock)
        ));
        Ok(1)
    });

    assert_eq!(kept.unwrap(), Some(1));
    lock().try_lock().unwrap();
    assert_eq!(agents.get("a").unwrap(), Some(a.clone()));
    assert!(has_layer(&root, &a.layers[0].digest));
    // No record names an image with no local Agentfile, so `then` finds out
    // what the store has of it.
    let image = agents.lock(&sha256(b"image")).unwrap();
    let image = agents.keep_then(&image, || Ok(7)).unwrap();
    assert_eq!(image, Some(7));
    // With no such agent, it calls nothing.
    let none = agents.keep_then(&agents.lock("b").unwrap(), || -> std::io::Result<()> {
        panic!("called")
    });
    assert_eq!(none.unwrap(), None);
}

// spec(Build): When no other build is storing layers, they also free every other layer that nothing needs, such as one that a failed or killed build stored.
#[test]
fn a_layer_no_agent_recorded_is_freed_once_no_build_holds_it() {
    let root = store_root("unrecorded");
    let agents = Agents::new(&root);
    let store = Layers::new(&root);
    let recorded = layers(&root, &["recorded"]);
    // What a killed build left, and what a build that goes on has put.
    let left = layers(&root, &["left"]);
    store.open(&left[0].digest).unwrap();
    let copy = root.join("plain-layers").join(&left[0].digest);
    let held = store.hold().unwrap();
    let building = layers(&root, &["building"]);
    agents
        .record(&agent("a", "/work/a", recorded.clone()), false)
        .unwrap();

    // While a build holds the layers, only what a record named is freed.
    agents.remove("a").unwrap();
    assert!(!has_layer(&root, &recorded[0].digest));
    assert!(has_layer(&root, &left[0].digest));
    assert!(copy.exists());
    assert!(has_layer(&root, &building[0].digest));

    // The build records its agent, and the next rebuild, which holds the
    // layers itself until it has recorded it, frees what no record names.
    let mut built = agent("b", "/work/b", building.clone());
    let lock = agents.lock("b").unwrap();
    (agents.record_moving(&lock, &built, false, Some(held), |_| Ok(()))).unwrap();
    assert!(has_layer(&root, &left[0].digest));
    let held = store.hold().unwrap();
    built.layers.extend(layers(&root, &["added"]));
    (agents.record_moving(&lock, &built, false, Some(held), |_| Ok(()))).unwrap();
    assert!(!has_layer(&root, &left[0].digest));
    assert!(!copy.exists());
    for layer in &built.layers {
        assert!(has_layer(&root, &layer.digest));
    }
}

#[test]
fn removing_an_agent_that_is_not_there_does_nothing() {
    let root = store_root("remove-missing");
    let agents = Agents::new(&root);

    assert!(!agents.remove("notes").unwrap());
    assert_eq!(
        agents.remove("Not-A-Name").unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
}

#[test]
fn rebuilding_frees_the_layers_only_the_old_record_used() {
    let root = store_root("rebuild-frees");
    let agents = Agents::new(&root);
    let old = layers(&root, &["kept", "dropped", "shared"]);
    let other = layers(&root, &["shared"]);
    agents
        .record(&agent("other", "/work/other", other), false)
        .unwrap();
    agents
        .record(&agent("notes", "/work/notes", old.clone()), false)
        .unwrap();

    let new = layers(&root, &["kept", "added"]);
    agents
        .record(&agent("notes", "/work/notes", new.clone()), false)
        .unwrap();

    assert!(has_layer(&root, &old[0].digest));
    assert!(!has_layer(&root, &old[1].digest));
    assert!(has_layer(&root, &old[2].digest));
    assert!(has_layer(&root, &new[1].digest));
}

#[test]
fn a_layer_key_maps_to_the_digest_an_agent_recorded() {
    let root = store_root("key");
    let agents = Agents::new(&root);
    let recorded = layers(&root, &["one", "two"]);
    assert_eq!(agents.layer("key one").unwrap(), None);

    agents
        .record(&agent("notes", "/work/notes", recorded.clone()), false)
        .unwrap();

    assert_eq!(
        agents.layer("key one").unwrap(),
        Some(recorded[0].digest.clone())
    );
    assert_eq!(
        agents.layer("key two").unwrap(),
        Some(recorded[1].digest.clone())
    );
    assert_eq!(agents.layer("key three").unwrap(), None);

    agents.remove("notes").unwrap();

    assert_eq!(agents.layer("key one").unwrap(), None);
}

#[test]
fn an_unfinished_record_is_never_taken_for_an_agent() {
    let root = store_root("unfinished");
    let agents = Agents::new(&root);
    let dir = root.join("agents");
    fs::create_dir_all(&dir).unwrap();
    // Every name this process could pick next, as a writer with the same
    // process id would have left them when it was killed.
    let stale: Vec<PathBuf> = (0..1000)
        .map(|id| dir.join(format!(".notes.{}.{id}", std::process::id())))
        .collect();
    for path in &stale {
        fs::write(path, "DIRECTORY /wo").unwrap();
    }

    assert!(agents.list().unwrap().agents.is_empty());
    let recorded = agent("notes", "/work/notes", Vec::new());
    agents.record(&recorded, false).unwrap();
    assert_eq!(agents.list().unwrap().agents, vec![recorded]);
    assert!(stale.iter().all(|path| path.exists()));
}

#[test]
fn a_reader_sees_a_whole_record_or_the_one_before_it() {
    let root = store_root("atomic");
    let versions: Vec<Agent> = ["a", "b"]
        .iter()
        .map(|fill| {
            let mut version = agent("notes", "/work/notes", Vec::new());
            // Long enough that a write in place would be seen half done.
            version.declared = (0..2000)
                .map(|i| declared("SHARE", &[&format!("./{fill}{i}"), "/work"]))
                .collect();
            version
        })
        .collect();
    Agents::new(&root).record(&versions[0], false).unwrap();
    let done = Arc::new(AtomicBool::new(false));

    let writer = {
        let (root, versions, done) = (root.clone(), versions.clone(), done.clone());
        thread::spawn(move || {
            let agents = Agents::new(root);
            for i in 0..200 {
                agents.record(&versions[(i + 1) % 2], false).unwrap();
            }
            done.store(true, Ordering::Relaxed);
        })
    };
    let agents = Agents::new(&root);
    let mut reads = 0;
    while !done.load(Ordering::Relaxed) {
        let read = agents.get("notes").unwrap().unwrap();
        assert!(versions.contains(&read), "a torn record");
        reads += 1;
    }
    writer.join().unwrap();
    assert!(reads > 0);
}

/// Puts the layers and records the agent, as a build would. A layer that
/// another writer freed after the put is not found, and the build puts it
/// again.
fn build(agents: &Agents, root: &Path, name: &str, contents: &[&str]) -> Agent {
    loop {
        let held = Layers::new(root).hold().unwrap();
        let recorded = agent(name, &format!("/work/{name}"), layers(root, contents));
        let lock = agents.lock(name).unwrap();
        match agents.record_moving(&lock, &recorded, false, Some(held), |_| Ok(())) {
            Ok(_) => return recorded,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => panic!("{error}"),
        }
    }
}

#[test]
fn concurrent_builds_and_removals_never_record_a_freed_layer() {
    let root = store_root("concurrent");

    let writers: Vec<_> = (0..8)
        .map(|i| {
            let root = root.clone();
            thread::spawn(move || {
                let agents = Agents::new(&root);
                let name = format!("agent-{i}");
                for _ in 0..50 {
                    let built = build(&agents, &root, &name, &["shared", &name]);
                    // No other writer frees a layer this record names.
                    for _ in 0..5 {
                        for layer in &built.layers {
                            assert!(has_layer(&root, &layer.digest), "{name} lost a layer");
                        }
                        thread::yield_now();
                    }
                    assert!(agents.remove(&name).unwrap());
                }
                build(&agents, &root, &name, &["shared", &name]);
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }

    let agents = Agents::new(&root).list().unwrap().agents;
    assert_eq!(agents.len(), 8);
    for agent in agents {
        for layer in agent.layers {
            assert!(
                has_layer(&root, &layer.digest),
                "{} lost a layer",
                agent.name
            );
        }
    }
}

#[test]
fn edition_defaults_to_1_on_legacy_records_parses_future_editions_and_rejects_malformed() {
    let root = store_root("edition");
    let agents = Agents::new(&root);
    let dir = root.join("agents");
    fs::create_dir_all(&dir).unwrap();

    // Legacy pre-v0.1.0 record without `EDITION` defaults to edition 1.
    fs::write(
        dir.join("legacy"),
        "DIRECTORY /work/legacy\nAGENTFILE /work/legacy/Agentfile\nAGENT claude\n",
    )
    .unwrap();
    let legacy = agents.get("legacy").unwrap().unwrap();
    assert_eq!(legacy.edition, 1);

    // Future edition record parses its edition and preserves future
    // declaration lines without failing syntax validation.
    fs::write(
        dir.join("future"),
        "EDITION 2\nDIRECTORY /work/future\nAGENTFILE /work/future/Agentfile\nAGENT claude\nFUTURE_LINE foo bar\n",
    )
    .unwrap();
    let future = agents.get("future").unwrap().unwrap();
    assert_eq!(future.edition, 2);
    assert_eq!(future.declared.last().unwrap().name, "FUTURE_LINE");

    // Recording edition 0 is refused.
    let mut zero = agent("zero", "/work/zero", Vec::new());
    zero.edition = 0;
    assert_eq!(
        agents.record(&zero, false).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );

    // Malformed or duplicate `EDITION` lines are `InvalidData`.
    let head = "DIRECTORY /work/bad\nAGENTFILE /work/bad/Agentfile\nAGENT claude\n";
    for bad in [
        format!("EDITION\n{head}"),
        format!("EDITION 0\n{head}"),
        format!("EDITION 01\n{head}"),
        format!("EDITION abc\n{head}"),
        format!("EDITION 1 2\n{head}"),
        format!("EDITION 1\nEDITION 1\n{head}"),
        format!("EDITION 99999999999999999999999999\n{head}"),
    ] {
        fs::write(dir.join("bad"), &bad).unwrap();
        assert_eq!(
            agents.get("bad").unwrap_err().kind(),
            ErrorKind::InvalidData,
            "{bad:?}"
        );
    }
}

#[test]
fn listing_isolates_unreadable_records_and_invalid_names() {
    let root = store_root("list-isolate");
    let agents = Agents::new(&root);
    let alpha = agent("alpha", "/work/alpha", Vec::new());
    let zeta = agent("zeta", "/work/zeta", Vec::new());
    agents.record(&alpha, false).unwrap();
    agents.record(&zeta, false).unwrap();

    let dir = root.join("agents");
    fs::write(dir.join("broken"), "DIRECTORY /work/broken\nBOGUS\n").unwrap();
    fs::write(dir.join("Bad_Name"), "DIRECTORY /work/bad\n").unwrap();

    let listed = agents.list().unwrap();
    assert_eq!(listed.agents, vec![alpha, zeta]);
    let bad_names: Vec<&str> = listed
        .unreadable
        .iter()
        .map(|item| item.name.as_str())
        .collect();
    assert_eq!(bad_names, vec!["Bad_Name", "broken"]);
}

#[test]
fn removing_an_agent_keeps_layers_of_future_edition_and_skips_freeing_when_unreadable_exists() {
    let root = store_root("free-safety");
    let agents = Agents::new(&root);
    let shared = layers(&root, &["shared", "only-a"]);
    agents
        .record(&agent("a", "/work/a", shared.clone()), false)
        .unwrap();
    let mut future = agent("future", "/work/future", vec![shared[0].clone()]);
    future.edition = 2;
    agents.record(&future, false).unwrap();

    // Removing `a` frees `only-a` and keeps `shared` used by edition-2 `future`.
    assert!(agents.remove("a").unwrap());
    assert!(has_layer(&root, &shared[0].digest));
    assert!(!has_layer(&root, &shared[1].digest));

    // A stray file with an invalid agent name doesn't block freeing layers.
    let stray_only = layers(&root, &["stray-only"]);
    agents
        .record(&agent("stray", "/work/stray", stray_only.clone()), false)
        .unwrap();
    fs::write(root.join("agents/README"), "not an agent\n").unwrap();
    assert!(agents.remove("stray").unwrap());
    assert!(!has_layer(&root, &stray_only[0].digest));
    fs::remove_file(root.join("agents/README")).unwrap();

    // When an unreadable valid-named sibling record exists, removing another
    // agent still succeeds and conservatively skips freeing layers. It still
    // removes what a killed writer left.
    let kept = layers(&root, &["kept"]);
    agents
        .record(&agent("b", "/work/b", kept.clone()), false)
        .unwrap();
    fs::write(root.join("agents/broken"), "BOGUS\n").unwrap();
    let unfinished = root.join("zstd-layers/.layer.1.0");
    fs::write(&unfinished, b"").unwrap();

    // Each such record is named, and a stray file isn't.
    fs::write(root.join("agents/README"), "not an agent\n").unwrap();
    fs::write(root.join("agents/also-broken"), "BOGUS\n").unwrap();
    let named = |unreadable: Vec<Unreadable>| -> Vec<String> {
        unreadable.into_iter().map(|item| item.name).collect()
    };
    let lock = agents.lock("b").unwrap();
    let rebuilt = agent("b", "/work/b", kept.clone());
    let recorded = agents
        .record_moving(&lock, &rebuilt, false, None, |_| Ok(()))
        .unwrap();
    assert_eq!(recorded.replaced, None);
    assert_eq!(named(recorded.unreadable), ["also-broken", "broken"]);

    let (removed, (), unreadable) = agents.remove_then(&lock, || Ok(())).unwrap();
    assert!(removed);
    assert_eq!(named(unreadable), ["also-broken", "broken"]);
    assert!(!unfinished.exists());
    assert_eq!(agents.get("b").unwrap(), None);
    assert!(has_layer(&root, &kept[0].digest));
}

/// What can be left of a record that can't be read: nothing, zeros, half of a
/// line, and bytes that aren't text.
const DAMAGED: [&[u8]; 4] = [b"", &[0; 40], b"EDITION 1\nDIRECTO", &[0xff, 0xfe]];

#[test]
fn removing_an_agent_whose_record_can_t_be_read_frees_its_layers() {
    let root = store_root("remove-damaged");
    let agents = Agents::new(&root);
    for damaged in DAMAGED {
        let kept = agent("kept", "/work/kept", layers(&root, &["shared"]));
        agents.record(&kept, false).unwrap();
        let own = layers(&root, &["shared", "own"]);
        agents
            .record(&agent("a", "/work/a", own.clone()), false)
            .unwrap();
        fs::write(root.join("agents/a"), damaged).unwrap();
        agents.get("a").unwrap_err();

        assert!(agents.remove("a").unwrap(), "{damaged:?}");

        assert_eq!(agents.get("a").unwrap(), None);
        assert!(has_layer(&root, &own[0].digest));
        assert!(!has_layer(&root, &own[1].digest));
        assert_eq!(agents.get("kept").unwrap(), Some(kept));
    }
}

#[test]
fn only_asking_to_replace_replaces_a_record_that_can_t_be_read() {
    let root = store_root("replace-damaged");
    let agents = Agents::new(&root);
    for damaged in DAMAGED {
        let old = layers(&root, &["old"]);
        agents
            .record(&agent("a", "/work/a", old.clone()), true)
            .unwrap();
        fs::write(root.join("agents/a"), damaged).unwrap();
        let new = agent("a", "/work/a", layers(&root, &["new"]));

        let error = agents.record(&new, false).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData, "{damaged:?}");
        assert_eq!(fs::read(root.join("agents/a")).unwrap(), damaged);

        // No directory is known to move from, and the agent isn't a new one
        // either, whose name's state would go.
        let lock = agents.lock("a").unwrap();
        let recorded = agents
            .record_moving(&lock, &new, true, None, |from| panic!("{from:?}"))
            .unwrap();
        assert_eq!(recorded.replaced, Some(error.to_string()));
        assert_eq!(recorded.unreadable, []);
        assert_eq!(agents.get("a").unwrap(), Some(new.clone()));
        assert!(!has_layer(&root, &old[0].digest));
        assert!(has_layer(&root, &new.layers[0].digest));
    }
}

/// Writes what repositories the home of the agent `name` holds: one shown
/// from each of `shown`, and `left` to free.
fn repositories(root: &Path, name: &str, shown: &[&Layer], left: &[&Layer]) -> PathBuf {
    let state = state(root, name);
    fs::create_dir_all(&state).unwrap();
    let written = Repositories {
        shown: (shown.iter().enumerate())
            .map(|(n, layer)| (format!("/home/agent/a \"repo\" {n}"), layer.digest.clone()))
            .collect::<BTreeMap<_, _>>(),
        left: left.iter().map(|layer| layer.digest.clone()).collect(),
    };
    written.write(&state).unwrap();
    assert_eq!(Repositories::read(&state).unwrap(), written);
    state
}

#[test]
fn a_layer_that_a_repository_in_a_home_depends_on_is_not_freed() {
    let root = store_root("repositories");
    let agents = Agents::new(&root);
    let old = layers(&root, &["old repo", "old other"]);
    let new = layers(&root, &["new repo"]);
    agents
        .record(&agent("a", "/work/a", old.clone()), false)
        .unwrap();
    let state = repositories(&root, "a", &[&old[0]], &[]);

    // A rebuild frees what the home doesn't need.
    agents
        .record(&agent("a", "/work/a", new.clone()), false)
        .unwrap();
    assert!(has_layer(&root, &old[0].digest));
    assert!(!has_layer(&root, &old[1].digest));
    agents.free_left("a").unwrap();
    assert!(has_layer(&root, &old[0].digest));

    // The next run moved the repository off the old layer. A layer that
    // something else needs by then stays.
    let mut both = new.clone();
    both.extend(layers(&root, &["other"]));
    agents
        .record(&agent("b", "/work/b", vec![both[1].clone()]), false)
        .unwrap();
    repositories(&root, "a", &[&new[0]], &[&old[0], &both[1]]);
    // While what an agent needs can't be read, it frees none, and still
    // knows them.
    let bad = root.join("agents/bad");
    fs::write(&bad, "bad").unwrap();
    agents.free_left("a").unwrap();
    assert!(has_layer(&root, &old[0].digest));
    assert_eq!(Repositories::read(&state).unwrap().left.len(), 2);
    fs::remove_file(&bad).unwrap();
    agents.free_left("a").unwrap();
    assert!(!has_layer(&root, &old[0].digest));
    assert!(has_layer(&root, &both[1].digest));
    assert!(has_layer(&root, &new[0].digest));
    assert_eq!(Repositories::read(&state).unwrap().left, BTreeSet::new());

    // The agent goes, and its state stays, as while a run is active.
    assert!(agents.remove("a").unwrap());
    assert!(has_layer(&root, &new[0].digest));
    // Its state goes too.
    let (removed, (), _) = agents
        .remove_then(&agents.lock("a").unwrap(), || fs::remove_dir_all(&state))
        .unwrap();
    assert!(!removed);
    assert!(!has_layer(&root, &new[0].digest));
}

#[test]
fn removing_an_agent_s_state_frees_the_layers_only_its_home_needed() {
    let root = store_root("reset-repositories");
    let agents = Agents::new(&root);
    let [old, left, new] = &layers(&root, &["old", "left", "new"])[..] else {
        panic!("three layers");
    };
    agents
        .record(&agent("a", "/work/a", vec![new.clone()]), false)
        .unwrap();
    let state = repositories(&root, "a", &[old], &[left]);
    let kept = agents
        .keep_then(&agents.lock("a").unwrap(), || fs::remove_dir_all(&state))
        .unwrap();
    assert_eq!(kept, Some(()));
    assert!(!has_layer(&root, &old.digest));
    assert!(!has_layer(&root, &left.digest));
    assert!(has_layer(&root, &new.digest));
}

#[test]
fn a_copy_that_an_image_brought_stays_while_a_home_needs_it() {
    let root = store_root("brought-repositories");
    let agents = Agents::new(&root);
    let image = sha256(b"image");
    let old = layers(&root, &["old"]).remove(0);
    // The store has only the copy, as when an image brought its own layers.
    Layers::new(&root).open(&old.digest).unwrap();
    fs::remove_file(root.join("zstd-layers").join(&old.digest)).unwrap();
    let copy = root.join("plain-layers").join(&old.digest);
    let state = repositories(&root, &image, &[&old], &[]);
    agents
        .record(&agent("a", "/work/a", Vec::new()), false)
        .unwrap();

    agents.remove("a").unwrap();
    assert!(copy.exists());

    let lock = agents.lock(&image).unwrap();
    agents
        .keep_then(&lock, || fs::remove_dir_all(&state))
        .unwrap();
    assert!(!copy.exists());
}

#[test]
fn recording_a_new_agent_frees_the_layers_only_a_removed_one_s_home_needed() {
    let root = store_root("removed-repositories");
    let agents = Agents::new(&root);
    let [old, left, both] = &layers(&root, &["old", "left", "both"])[..] else {
        panic!("three layers");
    };
    let state = repositories(&root, "a", &[old, both], &[left]);
    let new = agent("a", "/work/a", vec![both.clone()]);
    let lock = agents.lock("a").unwrap();
    let record = |before: &dyn Fn() -> std::io::Result<()>| {
        let held = Layers::new(&root).hold().unwrap();
        agents.record_moving(&lock, &new, false, Some(held), |from| {
            assert_eq!(from, None);
            before()
        })
    };

    // State that can't go stops the record.
    record(&|| Err(ErrorKind::ResourceBusy.into())).unwrap_err();
    assert_eq!(agents.get("a").unwrap(), None);
    assert!(has_layer(&root, &old.digest));

    record(&|| fs::remove_dir_all(&state)).unwrap();
    assert_eq!(agents.get("a").unwrap(), Some(new.clone()));
    assert!(!has_layer(&root, &old.digest));
    assert!(!has_layer(&root, &left.digest));
    assert!(has_layer(&root, &both.digest));
}

#[test]
fn repositories_that_can_t_be_read_free_no_layer() {
    let root = store_root("bad-repositories");
    let agents = Agents::new(&root);
    let old = layers(&root, &["old"]);
    agents
        .record(&agent("a", "/work/a", old.clone()), false)
        .unwrap();
    let state = state(&root, "other");
    fs::create_dir_all(&state).unwrap();
    let digest = &old[0].digest;
    for bad in [
        "LAYER /home/agent/repo".to_string(),
        format!("LAYER {digest}"),
        format!("LAYER /home/agent/repo {digest} more"),
        format!("FREE /home/agent/repo {digest}"),
        format!("OTHER {digest}"),
        format!("FREE {}", &digest[1..]),
    ] {
        fs::write(state.join("repositories"), &bad).unwrap();
        let error = Repositories::read(&state).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData, "{bad}");
    }
    assert!(agents.remove("a").unwrap());
    assert!(has_layer(&root, digest));
}

//! What an `ADD` copies into its layer, by SPEC.md's `### ADD`. The layer's
//! image is read back with a small EROFS reader. The `erofs` crate's own
//! tests check the format against the kernel's documentation.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

mod common;

use agentfile::{Add, GuestPath, Harness};
use ap::add::Layer;
use ap::paths::HostPath;
use common::erofs::{Entry, Image, read_image};
use common::mkfifo;

/// A test's own directory, holding a build context and a home directory.
struct Scratch {
    root: PathBuf,
    context: PathBuf,
    home: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("add")
            .join(name);
        let _ = fs::remove_dir_all(&root);
        let context = root.join("context");
        let home = root.join("home");
        fs::create_dir_all(&context).unwrap();
        fs::create_dir_all(&home).unwrap();
        Scratch {
            root,
            context,
            home,
        }
    }

    fn host(&self, source: &str) -> HostPath {
        HostPath::resolve(source, &self.context, &self.home).unwrap()
    }

    /// Reads `ADD <source> <guest>`.
    fn read(&self, source: &str, guest: &str) -> Layer {
        Layer::read(&add(source, Some(guest)), &self.host(source), guest).unwrap()
    }
}

fn add(source: &str, destination: Option<&str>) -> Add {
    Add {
        line: 1,
        source: source.to_string(),
        destination: destination.map(str::to_string),
    }
}

/// Binds a Unix socket at `path`, however long the checkout's path is.
///
/// A socket address holds about 104 bytes, fewer than a deep checkout's
/// target directory needs, so this binds through a short link in `/tmp` to the
/// socket's directory, and removes the link afterwards.
fn bind(path: &Path) -> UnixListener {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let link = PathBuf::from(format!("/tmp/ap-add-{}-{n}", std::process::id()));
    let _ = fs::remove_file(&link);
    symlink(path.parent().unwrap(), &link).unwrap();
    let socket = UnixListener::bind(link.join(path.file_name().unwrap()));
    fs::remove_file(&link).unwrap();
    socket.unwrap()
}

/// Writes `text` at `path` with mode 644, and makes each directory above it
/// that is missing with mode 755, whatever the umask.
fn write(path: &Path, text: &str) {
    make_dirs(path.parent().unwrap());
    fs::write(path, text).unwrap();
    chmod(path, 0o644);
}

fn make_dirs(path: &Path) {
    if !path.exists() {
        make_dirs(path.parent().unwrap());
        fs::create_dir(path).unwrap();
        chmod(path, 0o755);
    }
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn file(mode: u16, text: &str) -> Entry {
    Entry::File(mode, text.as_bytes().to_vec())
}

fn link(target: &str) -> Entry {
    Entry::Symlink(target.as_bytes().to_vec())
}

/// Every path in the image, the root as `/`.
fn contents(image: &[u8]) -> BTreeMap<String, Entry> {
    read_image(image).0
}

/// The user and group id of every path in the image, the root as `/`.
fn owners(image: &[u8]) -> BTreeMap<String, (u16, u16)> {
    read_image(image).1
}

/// The paths below `/home/agent`.
fn under_home(image: &[u8]) -> BTreeMap<String, Entry> {
    contents(image)
        .into_iter()
        .filter_map(|(path, entry)| {
            let rest = path.strip_prefix("/home/agent/")?;
            Some((rest.to_string(), entry))
        })
        .collect()
}

// spec(ADD): `ADD` copies a host file or directory into the image at build time.
#[test]
fn a_file_and_a_directory_are_copied_with_their_modes() {
    let s = Scratch::new("copies");
    write(&s.context.join("notes.txt"), "notes");
    chmod(&s.context.join("notes.txt"), 0o600);
    write(&s.context.join("tools/run.sh"), "#!/bin/sh\n");
    chmod(&s.context.join("tools/run.sh"), 0o755);
    write(&s.context.join("tools/lib/a.txt"), "a");
    chmod(&s.context.join("tools/lib"), 0o750);

    let notes = s.read("./notes.txt", "/opt/notes.txt").image().unwrap();
    let all = contents(&notes);
    assert_eq!(all["/opt/notes.txt"], file(0o600, "notes"));
    assert_eq!(all["/opt"], Entry::Dir(0o755));
    assert_eq!(all["/"], Entry::Dir(0o755));
    assert_eq!(all.len(), 3, "{all:?}");

    let tools = s.read("./tools", "/opt/tools").image().unwrap();
    let all = contents(&tools);
    assert_eq!(all["/opt/tools/run.sh"], file(0o755, "#!/bin/sh\n"));
    assert_eq!(all["/opt/tools/lib"], Entry::Dir(0o750));
    assert_eq!(all["/opt/tools/lib/a.txt"], file(0o644, "a"));
    assert_eq!(all.len(), 6, "{all:?}");
}

// spec(ADD): `ADD` copies a host file or directory into the image at build time.
#[test]
fn a_file_of_any_name_and_content_is_copied_as_it_is() {
    let s = Scratch::new("arbitrary");
    let every_byte: Vec<u8> = (0..=u8::MAX).cycle().take(3 * 4096 + 1).collect();
    let files = [
        ("data.sqlite", every_byte.as_slice()),
        ("empty", b""),
        (".hidden/no extension", b"\0"),
        ("Agentfile", b"AGENT codex\n"),
        ("a\nb \"c\" \u{e9}\u{1f600}", b"\r\n"),
    ];
    for (path, bytes) in files {
        write(&s.context.join("any").join(path), "");
        fs::write(s.context.join("any").join(path), bytes).unwrap();
    }

    for guest in ["/opt/any", "/home/agent/any"] {
        let all = contents(&s.read("./any", guest).image().unwrap());
        for (path, bytes) in files {
            let copied = &all[&format!("{guest}/{path}")];
            assert_eq!(copied, &Entry::File(0o644, bytes.to_vec()), "{path:?}");
        }
    }
}

#[test]
fn setuid_setgid_and_sticky_bits_are_dropped() {
    let s = Scratch::new("setuid");
    write(&s.context.join("tool"), "x");
    chmod(&s.context.join("tool"), 0o6755);
    fs::create_dir(s.context.join("shared")).unwrap();
    chmod(&s.context.join("shared"), 0o1777);
    let file_image = s.read("./tool", "/opt/tool").image().unwrap();
    assert_eq!(contents(&file_image)["/opt/tool"], file(0o755, "x"));
    let dir_image = s.read("./shared", "/opt/shared").image().unwrap();
    assert_eq!(contents(&dir_image)["/opt/shared"], Entry::Dir(0o777));
}

// spec(ADD): In the guest, what `ADD` copies belongs to the user `agent`, with its read, write, and execute bits from the host.
// spec(ADD): A directory that `ADD` makes above it, outside `/home/agent`, belongs to root.
#[test]
fn the_content_belongs_to_agent_and_the_directories_above_it_to_root() {
    let s = Scratch::new("owners");
    write(&s.context.join("src/private.txt"), "private");
    chmod(&s.context.join("src/private.txt"), 0o600);
    write(&s.context.join("src/lib/a.txt"), "a");
    chmod(&s.context.join("src/lib"), 0o700);
    symlink("a.txt", s.context.join("src/lib/to-a")).unwrap();
    write(&s.context.join("tool"), "x");

    const ROOT: (u16, u16) = (0, 0);
    const AGENT: (u16, u16) = (1000, 1000);
    let image = s.read("./src", "/home/agent/work/src").image().unwrap();
    assert_eq!(
        contents(&image)["/home/agent/work/src/private.txt"],
        file(0o600, "private")
    );
    let want = [
        ("/", ROOT),
        ("/home", ROOT),
        // Under the home, the directories above the content are the
        // agent's too, so it can make files beside it.
        ("/home/agent", AGENT),
        ("/home/agent/work", AGENT),
        ("/home/agent/work/src", AGENT),
        ("/home/agent/work/src/lib", AGENT),
        ("/home/agent/work/src/lib/a.txt", AGENT),
        ("/home/agent/work/src/lib/to-a", AGENT),
        ("/home/agent/work/src/private.txt", AGENT),
    ];
    assert_eq!(
        owners(&image),
        BTreeMap::from(want.map(|(p, o)| (p.to_string(), o)))
    );

    let image = s.read("./tool", "/opt/tools/tool").image().unwrap();
    let want = [
        ("/", ROOT),
        ("/opt", ROOT),
        ("/opt/tools", ROOT),
        ("/opt/tools/tool", AGENT),
    ];
    assert_eq!(
        owners(&image),
        BTreeMap::from(want.map(|(p, o)| (p.to_string(), o)))
    );

    // A name that only starts like the home is outside it.
    let image = s.read("./tool", "/home/agents/tool").image().unwrap();
    let want = [
        ("/", ROOT),
        ("/home", ROOT),
        ("/home/agents", ROOT),
        ("/home/agents/tool", AGENT),
    ];
    assert_eq!(
        owners(&image),
        BTreeMap::from(want.map(|(p, o)| (p.to_string(), o)))
    );
}

// spec(Paths): When `ADD` or `SHARE` has no destination, the guest path follows one **mirror rule**.
#[test]
fn the_content_lands_at_the_guest_path_the_parser_resolved() {
    let s = Scratch::new("mirror");
    write(&s.context.join("prompts/review.md"), "review");
    let instructions = agentfile::parse("AGENT claude\nADD ./prompts\n").unwrap();
    let guest = GuestPath::read(&instructions, "context").unwrap();
    assert_eq!(guest[0].path, "/home/agent/prompts");
    let layer = Layer::read(
        &add("./prompts", None),
        &s.host("./prompts"),
        &guest[0].path,
    );
    let image = layer.unwrap().image().unwrap();
    assert_eq!(
        under_home(&image),
        BTreeMap::from([
            ("prompts".to_string(), Entry::Dir(0o755)),
            ("prompts/review.md".to_string(), file(0o644, "review")),
        ])
    );
}

/// How many bytes of its files a layer holds in memory.
const HELD: u64 = 16 << 20;

/// Makes a sparse file of `len` bytes at `path` that starts with `text`, with
/// the mode that [`write`] gives one.
fn sparse(path: &Path, text: &str, len: u64) {
    write(path, "");
    common::sparse(path, text.as_bytes(), len);
}

/// The error of a build that reads `result`.
fn error<T>(result: std::io::Result<T>) -> String {
    match result {
        Ok(_) => panic!("it was read"),
        Err(error) => error.to_string(),
    }
}

// spec(ADD): `ap build` keeps up to 16 MiB of a line's files in memory, reads each file that doesn't fit again as it writes the layer, and fails when one of those changed in between.
#[test]
fn a_file_past_what_a_layer_holds_is_read_again_and_must_be_the_same() {
    let s = Scratch::new("read-again");
    let data = s.context.join("data");
    let (held, late) = (data.join("a"), data.join("dir/late.txt"));
    let start = || {
        let _ = fs::remove_dir_all(&data);
        sparse(&held, "", HELD);
        write(&late, "late");
        s.read("./data", "/home/agent/data")
    };

    let layer = start();
    let key = layer.key.clone();
    write(&held, "changed");
    let found = under_home(&layer.image().unwrap());
    assert_eq!(found["data/dir/late.txt"], file(0o644, "late"));
    assert_eq!(found["data/a"], Entry::File(0o644, vec![0; HELD as usize]));

    let path = late.canonicalize().unwrap();
    let elsewhere = s.root.join("elsewhere");
    write(&elsewhere.join("late.txt"), "late");
    let dir = data.join("dir");
    let changes: [(&str, &dyn Fn()); 6] = [
        ("it changed while it was read", &|| write(&late, "last")),
        ("it changed while it was read", &|| write(&late, "later")),
        ("it changed while it was read", &|| write(&late, "lat")),
        ("No such file", &|| fs::remove_file(&late).unwrap()),
        ("it is a symlink", &|| {
            fs::remove_file(&late).unwrap();
            symlink(elsewhere.join("late.txt"), &late).unwrap();
        }),
        // The system's own words, which differ.
        ("", &|| {
            fs::remove_dir_all(&dir).unwrap();
            symlink(&elsewhere, &dir).unwrap();
        }),
    ];
    for (why, change) in changes {
        let layer = start();
        assert_eq!(layer.key, key);
        change();
        let error = error(layer.image());
        let named = format!("{}: {why}", path.display());
        assert!(error.starts_with(&named), "{error}");
    }

    start();
    write(&late, "last");
    assert_ne!(s.read("./data", "/home/agent/data").key, key);

    // One that `ADD` names is below no directory that it reads.
    let named = s.context.join("named");
    sparse(&named, "n", HELD + 1);
    let image = s.read("./named", "/opt/named").image().unwrap();
    let Entry::File(0o644, bytes) = &contents(&image)["/opt/named"] else {
        panic!("it isn't a file");
    };
    assert_eq!((bytes.len() as u64, bytes[0]), (HELD + 1, b'n'));
    let layer = s.read("./named", "/opt/named");
    write(&named, "changed");
    let error = error(layer.image());
    assert!(error.ends_with("it changed while it was read"), "{error}");
}

/// The size that the kernel gives for a file in `/proc` is 0, whatever it
/// holds, and `/proc/self/pagemap` holds hundreds of GiB. The kernel can
/// refuse the read of one byte that tells, and that is an error too.
#[cfg(target_os = "linux")]
#[test]
fn a_file_longer_than_its_size_is_not_read_to_its_end() {
    let s = Scratch::new("pagemap");
    for (source, why) in [
        ("/proc/self/pagemap", ""),
        ("/proc/version", "it changed while it was read"),
    ] {
        let host = s.host(source);
        let error = error(Layer::read(&add(source, None), &host, "/opt/file"));
        let named = format!("{}: {why}", host.path().display());
        assert!(error.starts_with(&named), "{error}");
    }
}

// spec(ADD): A file of 4 GiB or more is an error.
#[test]
fn a_file_of_4_gib_is_an_error() {
    let s = Scratch::new("too-large");
    sparse(&s.context.join("data/large"), "", 4 << 30);
    for source in ["./data", "./data/large"] {
        for limit in [None, Some(1 << 20)] {
            let read = Layer::read_limited(&add(source, None), &s.host(source), "/opt/a", limit);
            let path = s.context.join("data/large").canonicalize().unwrap();
            assert_eq!(
                error(read),
                format!(
                    "{}: it is 4 GiB or larger, and a layer holds no file that large",
                    path.display()
                )
            );
        }
    }
}

// spec(ADD): `ap build` fails when the `.gitignore` files that a line reads, and the files that `ap` may change for the harness, are over 16 MiB in all.
#[test]
fn files_that_are_read_whole_have_a_limit_in_all() {
    const WHOLE: u64 = 16 << 20;
    let s = Scratch::new("whole");
    let skills = s.context.join("skills");
    let why = "with it, the `.gitignore` files and the files that `ap` may change are over 16 MiB in all, the most that a build reads";
    let fails = |read: std::io::Result<Layer>, path: &str| {
        let path = skills.canonicalize().unwrap().join(path);
        assert_eq!(error(read), format!("{}: {why}", path.display()));
    };
    let add = add("./skills", None);
    let read = || Layer::read(&add, &s.host("./skills"), "/opt/skills");
    let skills_for =
        |harness| Layer::skills("./skills", &[], &s.host("./skills"), harness).map(|(it, _)| it);

    let text = |name: &str| {
        format!("---\nname: {name}\ndescription: Does it.\n---\n\n${{CLAUDE_SKILL_DIR}}/run\n")
    };
    sparse(&skills.join(".gitignore"), "#", WHOLE / 2);
    sparse(&skills.join("one/SKILL.md"), &text("one"), WHOLE / 2);
    read().unwrap();
    // It is past what the layer holds, and names its folder.
    let image = skills_for(Harness::Antigravity).unwrap().image().unwrap();
    let found = contents(&image);
    let Entry::File(_, one) = &found["/home/agent/.gemini/config/skills/one/SKILL.md"] else {
        panic!("it isn't a file");
    };
    let named = b"\n/home/agent/.gemini/config/skills/one/run\n\0";
    assert!(one.windows(named.len()).any(|it| it == named));

    write(&skills.join("two/SKILL.md"), &text("two"));
    fails(skills_for(Harness::Antigravity), "two/SKILL.md");
    // `ap` changes no skill for Claude Code.
    skills_for(Harness::Claude).unwrap();

    sparse(&skills.join("two/.gitignore"), "#", WHOLE / 2 + 1);
    fails(read(), "two/.gitignore");
}

// spec(ADD): `ap build` keeps up to 16 MiB of a line's files in memory, reads each file that doesn't fit again as it writes the layer, and fails when one of those changed in between.
#[test]
fn a_plugin_past_what_a_layer_holds_is_the_same() {
    let s = Scratch::new("late-plugin");
    let tools = s.context.join("tools");
    let front = "---\nname: review\ndescription: Reviews it.\n---\n\n";
    for (path, text) in [
        (
            ".claude-plugin/plugin.json",
            "{\"name\": \"tools\"}".to_string(),
        ),
        (
            ".mcp.json",
            "{\"mcpServers\": {\"notes\": {\"command\": \"${CLAUDE_PLUGIN_ROOT}/notes\"}}}"
                .to_string(),
        ),
        ("agents/review.md", format!("{front}Review.\n")),
        (
            "commands/check.md",
            "Run ${CLAUDE_PLUGIN_ROOT}/check.\n".to_string(),
        ),
        (
            "skills/review/SKILL.md",
            format!("{front}Run ${{CLAUDE_SKILL_DIR}}/run.\n"),
        ),
        ("skills/review/run", "run\n".to_string()),
    ] {
        write(&tools.join(path), &text);
    }
    // It is read first, so it leaves nothing for the others.
    let first = tools.join("!");
    for harness in [
        Harness::Claude,
        Harness::Codex,
        Harness::Antigravity,
        Harness::OpenCode,
    ] {
        let read = |len| {
            sparse(&first, "", len);
            let read = Layer::plugins("./tools", &[], &s.host("./tools"), harness);
            let (layer, plugins) = read.unwrap();
            let warnings = layer.warnings.clone();
            let mut found = contents(&layer.image().unwrap());
            found.retain(|path, _| !path.ends_with("/!"));
            (found, warnings, plugins)
        };
        let (held, late) = (read(0), read(HELD));
        assert!(held.0.len() > 8, "{harness:?}: {:?}", held.0);
        assert_eq!(held.0, late.0, "{harness:?}");
        assert_eq!(held.1, late.1, "{harness:?}");
        assert_eq!(format!("{:?}", held.2), format!("{:?}", late.2));
    }
}

// spec(ADD): `ADD` copies a host file or directory into the image at build time.
#[test]
fn the_image_needs_nothing_from_the_host_once_read() {
    let s = Scratch::new("part");
    write(&s.context.join("data/a.txt"), "a");
    let layer = s.read("./data", "/home/agent/data");
    fs::remove_dir_all(&s.context).unwrap();
    let image = layer.image().unwrap();
    assert_eq!(under_home(&image)["data/a.txt"], file(0o644, "a"));
}

// spec(Paths): Before any check, host paths are canonicalized: `.` and `..` are resolved and symlinks are followed, including a symlink you name directly.
#[test]
fn a_symlink_you_name_is_followed() {
    let s = Scratch::new("named-link");
    write(&s.context.join("real/a.txt"), "a");
    write(&s.context.join("real.txt"), "real");
    symlink("real", s.context.join("dir-link")).unwrap();
    symlink("real.txt", s.context.join("file-link")).unwrap();

    let dir = s.read("./dir-link", "/home/agent/d").image().unwrap();
    let dir = under_home(&dir);
    assert_eq!(dir["d"], Entry::Dir(0o755));
    assert_eq!(dir["d/a.txt"], file(0o644, "a"));

    let one = s.read("./file-link", "/home/agent/f").image().unwrap();
    assert_eq!(under_home(&one)["f"], file(0o644, "real"));
}

// spec(ADD): Inside a directory, symlinks are copied as symlinks and never followed.
#[test]
fn symlinks_inside_a_directory_are_copied_as_symlinks() {
    let s = Scratch::new("inner-links");
    write(&s.root.join("secret.txt"), "secret");
    write(&s.root.join("outside/b.txt"), "b");
    write(&s.context.join("data/a.txt"), "a");
    symlink("a.txt", s.context.join("data/to-a")).unwrap();
    symlink(s.root.join("secret.txt"), s.context.join("data/to-secret")).unwrap();
    symlink(s.root.join("outside"), s.context.join("data/to-dir")).unwrap();
    symlink("missing", s.context.join("data/dangling")).unwrap();

    let image = s.read("./data", "/home/agent/data").image().unwrap();
    let mut want = BTreeMap::from([
        ("data".to_string(), Entry::Dir(0o755)),
        ("data/a.txt".to_string(), file(0o644, "a")),
        ("data/to-a".to_string(), link("a.txt")),
        ("data/dangling".to_string(), link("missing")),
    ]);
    let secret = s.root.join("secret.txt");
    let outside = s.root.join("outside");
    want.insert("data/to-secret".into(), link(secret.to_str().unwrap()));
    want.insert("data/to-dir".into(), link(outside.to_str().unwrap()));
    assert_eq!(under_home(&image), want);
}

// spec(ADD): Special files (devices, sockets, FIFOs) are skipped with a warning.
#[test]
fn special_files_are_skipped_with_a_warning() {
    let s = Scratch::new("special");
    write(&s.context.join("data/a.txt"), "a");
    mkfifo(&s.context.join("data/pipe"));
    let _socket = bind(&s.context.join("data/sock"));

    let layer = s.read("./data", "/home/agent/data");
    let mut warnings = layer.warnings.clone();
    warnings.sort();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].contains("data/pipe"), "{warnings:?}");
    assert!(warnings[1].contains("data/sock"), "{warnings:?}");
    let image = layer.image().unwrap();
    assert_eq!(
        under_home(&image).into_keys().collect::<Vec<_>>(),
        ["data", "data/a.txt"]
    );

    // Named on its own, a FIFO is skipped too, and reading it doesn't hang.
    let named = s.read("./data/pipe", "/home/agent/pipe");
    assert_eq!(named.warnings.len(), 1, "{:?}", named.warnings);
    let image = named.image().unwrap();
    assert!(under_home(&image).is_empty());

    // So is a socket, which can't be opened at all.
    let named = s.read("./data/sock", "/home/agent/sock");
    assert_eq!(named.warnings.len(), 1, "{:?}", named.warnings);
    assert!(
        named.warnings[0].contains("data/sock"),
        "{:?}",
        named.warnings
    );
}

// spec(ADD): When `<src>` is a directory, files ignored by git (according to the `.gitignore` files inside it) are skipped.
#[test]
fn files_git_ignores_are_skipped_in_a_directory() {
    let s = Scratch::new("ignored");
    write(&s.context.join("data/.gitignore"), "*.log\nbuild/\n");
    write(&s.context.join("data/keep.txt"), "keep");
    write(&s.context.join("data/debug.log"), "log");
    write(&s.context.join("data/build/out.bin"), "out");
    write(&s.context.join("data/sub/.gitignore"), "local.txt\n");
    write(&s.context.join("data/sub/local.txt"), "local");
    write(&s.context.join("data/sub/other.log"), "log");
    write(&s.context.join("data/sub/kept.txt"), "kept");
    symlink("keep.txt", s.context.join("data/link.log")).unwrap();
    // Only the `.gitignore` files inside the directory count.
    write(&s.context.join(".gitignore"), "keep.txt\n");

    let image = s.read("./data", "/home/agent/data").image().unwrap();
    assert_eq!(
        under_home(&image).into_keys().collect::<Vec<_>>(),
        [
            "data",
            "data/.gitignore",
            "data/keep.txt",
            "data/sub",
            "data/sub/.gitignore",
            "data/sub/kept.txt",
        ]
    );
}

#[test]
fn a_symlinked_gitignore_and_one_inside_git_are_not_read() {
    let s = Scratch::new("ignored-like-git");
    write(&s.root.join("patterns"), "*.txt\n");
    write(&s.context.join("data/sub/a.txt"), "a");
    symlink(
        s.root.join("patterns"),
        s.context.join("data/sub/.gitignore"),
    )
    .unwrap();
    write(&s.context.join("data/.git/.gitignore"), "*\n");
    write(&s.context.join("data/.git/config"), "c");
    let image = s.read("./data", "/home/agent/data").image().unwrap();
    assert_eq!(
        under_home(&image).into_keys().collect::<Vec<_>>(),
        [
            "data",
            "data/.git",
            "data/.git/.gitignore",
            "data/.git/config",
            "data/sub",
            "data/sub/.gitignore",
            "data/sub/a.txt",
        ]
    );

    // It isn't even opened, so one over the limit is no error.
    let (data, host) = (add("./data", None), s.host("./data"));
    Layer::read_limited(&data, &host, "/home/agent/data", Some(1)).unwrap();

    // Nor is it read when the `.git` is what `ADD` names.
    let image = s.read("./data/.git", "/home/agent/git").image().unwrap();
    assert_eq!(
        under_home(&image).into_keys().collect::<Vec<_>>(),
        ["git", "git/.gitignore", "git/config"]
    );
}

// spec(ADD): A `.gitignore` never applies to a `.git` or to what is in it, but an ignored directory is skipped with the `.git` in it.
#[test]
fn a_gitignore_never_applies_to_git() {
    let s = Scratch::new("ignored-not-git");
    write(&s.context.join("data/.gitignore"), "build\nlogs\ntags\n");
    write(&s.context.join("data/.git/refs/heads/build"), "b");
    write(&s.context.join("data/.git/logs/HEAD"), "l");
    write(&s.context.join("data/.git/refs/tags/v1"), "t");
    write(&s.context.join("data/build/out.bin"), "out");
    write(&s.context.join("data/build/.git/config"), "c");
    let image = s.read("./data", "/home/agent/data").image().unwrap();
    assert_eq!(
        under_home(&image).into_keys().collect::<Vec<_>>(),
        [
            "data",
            "data/.git",
            "data/.git/logs",
            "data/.git/logs/HEAD",
            "data/.git/refs",
            "data/.git/refs/heads",
            "data/.git/refs/heads/build",
            "data/.git/refs/tags",
            "data/.git/refs/tags/v1",
            "data/.gitignore",
        ]
    );
}

/// In a linked worktree, `.git` is a file.
// spec(ADD): A `.gitignore` never applies to a `.git` or to what is in it, but an ignored directory is skipped with the `.git` in it.
#[test]
fn a_gitignore_that_matches_everything_leaves_git() {
    let s = Scratch::new("ignored-all-but-git");
    write(&s.context.join("all/.gitignore"), "*\n!tree\n");
    write(&s.context.join("all/.git/config"), "c");
    write(&s.context.join("all/a.txt"), "a");
    write(&s.context.join("all/tree/.git"), "gitdir: elsewhere\n");
    let image = s.read("./all", "/home/agent/all").image().unwrap();
    assert_eq!(
        under_home(&image).into_keys().collect::<Vec<_>>(),
        [
            "all",
            "all/.git",
            "all/.git/config",
            "all/tree",
            "all/tree/.git",
        ]
    );
}

/// A directory it can't look into might hold a `.gitignore`, so it can't
/// tell what git ignores there.
#[test]
fn a_directory_whose_gitignore_cant_be_checked_is_an_error() {
    let s = Scratch::new("ignored-unsearchable");
    let locked = s.context.join("data/locked");
    fs::create_dir_all(&locked).unwrap();
    // Listed, but not searched.
    chmod(&locked, 0o600);
    let result = Layer::read(&add("./data", None), &s.host("./data"), "/opt/data");
    chmod(&locked, 0o755);
    let Err(error) = result else {
        panic!("a directory that might hold a .gitignore was read");
    };
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("locked/.gitignore: "), "{error}");
}

// spec(ADD): A file named explicitly is always copied.
#[test]
fn a_file_named_explicitly_is_always_copied() {
    let s = Scratch::new("explicit");
    write(&s.context.join("data/.gitignore"), "*.log\n");
    write(&s.context.join("data/debug.log"), "log");
    write(&s.context.join(".gitignore"), "data/\n");
    let image = s
        .read("./data/debug.log", "/home/agent/debug.log")
        .image()
        .unwrap();
    assert_eq!(under_home(&image)["debug.log"], file(0o644, "log"));
}

#[test]
fn the_key_covers_the_instruction_its_arguments_and_every_file() {
    let s = Scratch::new("key");
    write(&s.context.join("data/a.txt"), "aaaa");
    write(&s.context.join("data/sub/b.txt"), "bbbb");
    let key = |source: &str, destination: Option<&str>, guest: &str| {
        Layer::read(&add(source, destination), &s.host(source), guest)
            .unwrap()
            .key
    };
    let first = key("./data", Some("/opt/data"), "/opt/data");
    assert_eq!(first.len(), 64);
    assert!(
        first
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );
    assert_eq!(key("./data", Some("/opt/data"), "/opt/data"), first);

    // Touching a file without changing it keeps the key.
    let later = SystemTime::now() + Duration::from_secs(3600);
    let b = fs::File::options()
        .write(true)
        .open(s.context.join("data/sub/b.txt"))
        .unwrap();
    b.set_modified(later).unwrap();
    drop(b);
    assert_eq!(key("./data", Some("/opt/data"), "/opt/data"), first);

    // The arguments as written count, even when they resolve the same.
    assert_ne!(key("data", Some("/opt/data"), "/opt/data"), first);
    assert_ne!(key("./data", None, "/opt/data"), first);
    assert_ne!(key("./data", Some("/opt/data"), "/srv/data"), first);

    // One byte of one file changes it.
    write(&s.context.join("data/sub/b.txt"), "bbbc");
    let changed = key("./data", Some("/opt/data"), "/opt/data");
    assert_ne!(changed, first);

    // So does a file's or a directory's mode, a name, or a symlink target.
    chmod(&s.context.join("data/sub/b.txt"), 0o600);
    let moded = key("./data", Some("/opt/data"), "/opt/data");
    assert_ne!(moded, changed);
    chmod(&s.context.join("data/sub"), 0o700);
    let dir_moded = key("./data", Some("/opt/data"), "/opt/data");
    assert_ne!(dir_moded, moded);
    fs::rename(
        s.context.join("data/sub/b.txt"),
        s.context.join("data/sub/c.txt"),
    )
    .unwrap();
    let renamed = key("./data", Some("/opt/data"), "/opt/data");
    assert_ne!(renamed, dir_moded);
    symlink("a.txt", s.context.join("data/l")).unwrap();
    let linked = key("./data", Some("/opt/data"), "/opt/data");
    assert_ne!(linked, renamed);
    fs::remove_file(s.context.join("data/l")).unwrap();
    symlink("b.txt", s.context.join("data/l")).unwrap();
    assert_ne!(key("./data", Some("/opt/data"), "/opt/data"), linked);
}

#[test]
fn the_key_covers_a_gitignore_that_ignores_itself() {
    let s = Scratch::new("key-gitignore");
    write(&s.context.join("data/.gitignore"), ".gitignore\n*.log\n");
    write(&s.context.join("data/a.txt"), "a");
    let key = || s.read("./data", "/opt/data").key;
    let first = key();
    write(
        &s.context.join("data/.gitignore"),
        ".gitignore\n*.log\n# x\n",
    );
    assert_ne!(key(), first);
}

#[test]
fn the_same_input_gives_the_same_image() {
    let s = Scratch::new("same");
    write(&s.context.join("data/z.txt"), "z");
    write(&s.context.join("data/a/b.txt"), "b");
    symlink("z.txt", s.context.join("data/m")).unwrap();
    let first = s.read("./data", "/home/agent/data").image().unwrap();
    let later = SystemTime::now() + Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(s.context.join("data/z.txt"))
        .unwrap()
        .set_modified(later)
        .unwrap();
    // A copy elsewhere, made in a different order, gives the same bytes.
    let other = Scratch::new("same-copy");
    symlink("z.txt", other.context.join("data-m")).unwrap();
    write(&other.context.join("data/a/b.txt"), "b");
    write(&other.context.join("data/z.txt"), "z");
    fs::rename(other.context.join("data-m"), other.context.join("data/m")).unwrap();
    let second = other.read("./data", "/home/agent/data").image().unwrap();
    assert_eq!(first, second);
    assert_eq!(s.read("./data", "/home/agent/data").image().unwrap(), first);
}

#[test]
fn files_are_read_through_the_handle_the_path_module_opened() {
    let s = Scratch::new("swapped");
    write(&s.context.join("data/a.txt"), "a");
    write(&s.root.join("elsewhere/secret.txt"), "secret");
    let host = s.host("./data");
    // Swapped for a symlink after the check.
    fs::rename(s.context.join("data"), s.context.join("old")).unwrap();
    symlink(s.root.join("elsewhere"), s.context.join("data")).unwrap();
    let Err(error) = Layer::read(&add("./data", None), &host, "/home/agent/data") else {
        panic!("a swapped symlink was followed");
    };
    assert!(
        error.to_string().contains("changed after it was checked"),
        "{error}"
    );
}

#[test]
fn a_special_file_behind_a_swapped_directory_is_an_error() {
    let s = Scratch::new("swapped-parent");
    mkfifo(&{
        fs::create_dir_all(s.context.join("data")).unwrap();
        s.context.join("data/pipe")
    });
    fs::create_dir_all(s.root.join("elsewhere")).unwrap();
    mkfifo(&s.root.join("elsewhere/pipe"));
    let host = s.host("./data/pipe");
    fs::rename(s.context.join("data"), s.context.join("old")).unwrap();
    symlink(s.root.join("elsewhere"), s.context.join("data")).unwrap();
    let result = Layer::read(&add("./data/pipe", None), &host, "/home/agent/pipe");
    let Err(error) = result else {
        panic!("a swapped directory was followed");
    };
    assert!(
        error.to_string().contains("changed after it was checked"),
        "{error}"
    );
}

#[test]
fn a_socket_behind_a_swapped_directory_is_an_error() {
    let s = Scratch::new("swapped-socket");
    write(&s.context.join("data/sock"), "placeholder");
    fs::create_dir_all(s.root.join("elsewhere")).unwrap();
    let _socket = bind(&s.root.join("elsewhere/sock"));
    let host = s.host("./data/sock");
    fs::rename(s.context.join("data"), s.context.join("old")).unwrap();
    symlink(s.root.join("elsewhere"), s.context.join("data")).unwrap();
    let result = Layer::read(&add("./data/sock", None), &host, "/home/agent/sock");
    let Err(error) = result else {
        panic!("a swapped directory was followed");
    };
    assert!(
        error.to_string().contains("changed after it was checked"),
        "{error}"
    );
}

#[test]
fn a_named_special_file_nobody_can_read_is_skipped() {
    let s = Scratch::new("unreadable-fifo");
    mkfifo(&s.context.join("pipe"));
    chmod(&s.context.join("pipe"), 0o000);
    let layer = s.read("./pipe", "/home/agent/pipe");
    assert_eq!(layer.warnings.len(), 1, "{:?}", layer.warnings);
}

#[test]
fn a_symlink_swapped_in_for_a_named_file_is_an_error() {
    let s = Scratch::new("swapped-file");
    write(&s.context.join("a.txt"), "a");
    write(&s.root.join("secret.txt"), "secret");
    let host = s.host("./a.txt");
    fs::remove_file(s.context.join("a.txt")).unwrap();
    symlink(s.root.join("secret.txt"), s.context.join("a.txt")).unwrap();
    let result = Layer::read(&add("./a.txt", None), &host, "/home/agent/a.txt");
    let Err(error) = result else {
        panic!("a swapped symlink was followed");
    };
    assert!(
        error.to_string().contains("changed after it was checked"),
        "{error}"
    );
}

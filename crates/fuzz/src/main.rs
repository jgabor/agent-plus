//! Feeds generated text to the code that reads untrusted input, and stops at
//! the first panic. It needs no fuzzing engine, so it builds on stable. Where
//! httparse, hyper, h2, iri-string, smoltcp, yaml-rust2's loader,
//! serde_json, png, tiny-skia, agent-client-protocol, nanocodec, bpe-openai,
//! `git`, `sha1sum`, or `tar` does the same job, a target compares the two.
//! miniz_oxide compresses the loose objects that `crates/git` and `git` both
//! read. Those crates build with no C compiler, so the fuzzer adds no C to
//! the tree. A run is reproduced by passing its seed again.

#![forbid(unsafe_code)]

use ap::runs::{End, FromRun};
use ap::terminal::Terminal;
use guest::mcp::{Calls, Carried, Client, Offered, Tool};
use guest::protocol::{
    Call, Computer, ConfigKey, ConfigSetting, Driver, FromCompositor, MAX_ACP, MAX_BODY, MAX_TEXT,
    PassThroughConfig, ProtocolError, Servers, Start, ToCompositor, ToGuest, ToHost,
};
use guest::session::Drive;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env;
use std::fs::{self, File};
use std::io::{BufRead, ErrorKind, Read, Write};
use std::num::NonZeroU16;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::panic;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, ExitCode, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use vmm::GuestMemory;
use vmm::gpu::{Gpu, HEIGHT, WIDTH};
use vmm::input::{
    ABS_X, ABS_Y, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, EV_ABS, EV_KEY, EV_REL, Event, Input, Kind,
    REL_HWHEEL, REL_WHEEL,
};
use vmm::virtio::Transport;

#[cfg(target_os = "linux")]
#[path = "../../compositor/tests/oracle/mod.rs"]
mod oracle;

#[path = "../../git/tests/plant/reftable.rs"]
mod planted;

#[path = "../../acp/tests/theirs/mod.rs"]
mod theirs;

/// Counts what a target holds, for one that has a limit on it.
#[global_allocator]
static COUNTING: counting_alloc::Counting = counting_alloc::Counting;

const USAGE: &str = "usage: fuzz <seconds> [seed]";
/// Inputs between looks at the clock.
const BATCH: u64 = 1024;
const MAX_EDITS: usize = 8;
const SPECIAL: [char; 10] = ['"', '\\', '\n', '\r', '\t', ' ', '#', '\0', 'é', '🦀'];

struct Target {
    name: &'static str,
    check: fn(&str),
    corpus: &'static [&'static str],
    words: &'static [&'static str],
}

/// The Ethernet header of a frame from the guest to the stack, in front of
/// an IPv4 packet.
macro_rules! to_stack_v4 {
    () => {
        "\x02ap\0\0\x02\x02ap\0\0\x0f\x08\0"
    };
}

/// The same, in front of an IPv6 packet.
macro_rules! to_stack_v6 {
    () => {
        "\x02ap\0\0\x02\x02ap\0\0\x0f\u{86}\u{dd}"
    };
}

/// The guest asks who has the gateway's IPv4 address, and so tells the
/// stack its own MAC address.
macro_rules! arp_request {
    () => {
        concat!(
            "\u{ff}\u{ff}\u{ff}\u{ff}\u{ff}\u{ff}\x02ap\0\0\x0f\x08\x06",
            "\0\x01\x08\0\x06\x04\0\x01\x02ap\0\0\x0f\x0a\0\x02\x0f\0\0\0\0\0\0\x0a\0\x02\x02",
        )
    };
}

/// The same over IPv6: a neighbor solicitation for the gateway's address.
macro_rules! neighbor_solicitation {
    () => {
        concat!(
            "33\u{ff}\0\0\x02\x02ap\0\0\x0f\u{86}\u{dd}",
            "`\0\0\0\0 :\u{ff}",
            "\u{fd}ap\0\0\0\0\0\0\0\0\0\0\0\0\x15\u{ff}\x02\0\0\0\0\0\0\0\0\0\x01\u{ff}\0\0\x02",
            "\u{87}\0,Q\0\0\0\0\u{fd}ap\0\0\0\0\0\0\0\0\0\0\0\0\x02\x01\x01\x02ap\0\0\x0f",
        )
    };
}

/// The preface that starts what an HTTP/2 client sends.
macro_rules! preface {
    () => {
        "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n"
    };
}

/// Four copies of `$text`.
macro_rules! four {
    ($text:expr) => {
        concat!($text, $text, $text, $text)
    };
}

/// A DATA frame as long as a frame can be before SETTINGS change it, 16384
/// bytes: on stream 1, or with the flags and the low byte of the stream
/// given.
macro_rules! longest_data {
    () => {
        longest_data!("\0", "\x01")
    };
    ($flags:literal, $stream:literal) => {
        concat!(
            "\0\x40\0\0",
            $flags,
            "\0\0\0",
            $stream,
            four!(four!(four!(four!(four!(four!("data")))))),
        )
    };
}

/// Stands for [`RUN`] spaces in what [`wire`] reads, so that a short input
/// can pass a limit of megabytes.
macro_rules! run {
    () => {
        "\u{e000}"
    };
}

/// A call that is under way until the app has sent all that it sends.
macro_rules! slow_call {
    () => {
        concat!(
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","#,
            r#""params":{"name":"launch","arguments":{"command":["x"]}}}"#,
            "\n",
        )
    };
}

/// The compositor's answer of a window with no title and no app.
macro_rules! window {
    () => {
        "\x17\0\0\0\x19\x02\0\0\0\0\0\0\0\0\0\0\0\x01\0\0\0\x01\0\0\0\0\0"
    };
}

/// As many windows as a list holds, 1024.
macro_rules! most_windows {
    () => {
        four!(four!(four!(four!(four!(window!())))))
    };
}

/// As many bytes as a PNG or a UI tree holds, 8 MiB, in parts with the tag
/// given.
macro_rules! longest {
    ($tag:literal) => {
        four!(four!(four!(four!(concat!("\x01\u{80}\0\0", $tag, run!())))))
    };
}

/// The `_meta` with which a request says that it is of `2026-07-28`.
macro_rules! modern {
    () => {
        concat!(
            r#""_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","#,
            r#""io.modelcontextprotocol/clientCapabilities":{}}"#,
        )
    };
}

const TARGETS: [Target; 59] = [
    Target {
        name: "agentfile",
        check: |input| {
            let _ = agentfile_input(input);
        },
        corpus: &[
            "",
            // Comments, CRLF line ends, a lowercase name, and quoted arguments.
            "# a comment\r\n\r\nagent claude\r\nshare ./out \"a b\" ro\r\nSHARE \"say \\\"hi\\\"\" C:\\work\r\n",
            // Settings, and text values in each form.
            concat!(
                "AGENT claude:2.1.319\nOS desktop\nMODEL opus\nEFFORT xhigh\nMODE auto\n",
                "COMPRESSION -3\nSYSTEM ~/.claude/CLAUDE.md\nSYSTEM Never push to main.\n",
                "SYSTEM\n```md\nYou review code.\n\n# Not a comment\n```\nPROMPT \"/review\"\n",
            ),
            // Sources in each form, with refs, escapes, and names.
            concat!(
                "AGENT codex:latest\nADD ./fixtures/database.sqlite\nADD ./prompts /opt/prompts\n",
                "REPO torvalds/linux\nREPO jgabor/agent-plus history\n",
                "REPO https://codeberg.org/forgejo/forgejo ~/src/forgejo\n",
                "REPO https://github.com/jgabor/agent-plus@v0.1 ./pinned history\n",
                "REPO ssh://git@[::1]:2222/team/tools.git@main\n",
                "PLUGIN anthropics/claude-plugins-official context7 github\n",
                "PLUGIN https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/context7\n",
                "SKILL anthropics/skills/skills/pdf@main\nSKILL ./skills/my-skill\n",
                "SKILL https://github.com/anthropics/skills pdf docx\n",
                "SKILL https://github.com/me/skills/tree/v%C3%A9/caf%C3%A9 café\n",
                "MCP example https://mcp.example.com/mcp\n",
                "MCP https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/github\n",
            ),
            // Variables, secrets, and what the guest sees of the host.
            concat!(
                "AGENT claude\nAUTH token\nENV LOG_LEVEL debug\nENV EDITOR ${EDITOR:-vi}\n",
                "ENV PRICE \"\\$5 for $USER\"\nSECRET GITHUB_TOKEN\n",
                "SECRET STRIPE_API_KEY @api.stripe.com @files.stripe.com\n",
                "SEAL DEPLOY_TOKEN @deploy.example.com. visible\nSEAL NPM_TOKEN visible\n",
                "SHARE . rw\nSHARE ./data /data\nSHARE ~/notes ro\nWORKDIR ~/app\n",
                "PERSIST sessions\nPERMISSIONS -write:.husky\nPERMISSIONS +read:.env.example\n",
                "PERMISSIONS -read:.env\nPORT 5173\nPORT 8080 9000\nNETWORK +\n",
            ),
            // Network rules of each kind, secrets bound to hosts they allow,
            // and the agents this one may call.
            concat!(
                "AGENT claude\nNETWORK -\nNETWORK +github.com\nNETWORK -gist.github.com:443\n",
                "NETWORK +https://codeberg.org/forgejo/forgejo\n",
                "NETWORK +http://example.com:8080/a%20b/\nNETWORK +10.0.0.0/8\n",
                "NETWORK -[2606:4700::]/32\nNETWORK +[::1]:8080\n",
                "SECRET GH_TOKEN\nSECRET FORGE_TOKEN @codeberg.org\n",
                "POLICY -\nPOLICY +reviewer\nPOLICY -tester\n",
            ),
        ],
        words: &[
            "AGENT",
            "OS",
            "SYSTEM",
            "PROMPT",
            "MODEL",
            "EFFORT",
            "MODE",
            "ADD",
            "REPO",
            "PLUGIN",
            "SKILL",
            "MCP",
            "COMPRESSION",
            "ENV",
            "SECRET",
            "SEAL",
            "AUTH",
            "SHARE",
            "WORKDIR",
            "PERSIST",
            "PERMISSIONS",
            "PORT",
            "NETWORK",
            "POLICY",
            "--",
            "--force",
            "\"\"",
            "\\\"",
            "\\\\",
            " rw",
            // What Claude Code's adapter keeps.
            "\nENV DISABLE_AUTOUPDATER 0\n",
            "\nSECRET ANTHROPIC_API_KEY\n",
            "\nSEAL KEY @api.anthropic.com\n",
            "\nNETWORK +https://api.anthropic.com/\n",
        ],
    },
    Target {
        name: "device",
        check: |input| {
            device_input(input);
        },
        corpus: &[
            "",
            // A queue with one chain of two descriptors.
            concat!(
                "set 0x38 8 4\nset 0x80 0x1000 4\nset 0x90 0x2000 4\nset 0xa0 0x3000 4\n",
                "set 0x44 1 4\nset 0x70 4 4\n",
                "mem 0x1000 0x4000\nmem 0x1008 0x1000100000010\n",
                "mem 0x1010 0x5000\nmem 0x1018 0x200000040\n",
                "mem 0x2000 0x10000\nrun\n",
            ),
            // A descriptor that names itself.
            concat!(
                "set 0x38 8 4\nset 0x80 0x1000 4\nset 0x90 0x2000 4\nset 0xa0 0x3000 4\n",
                "set 0x44 1 4\nset 0x70 4 4\nmem 0x1000 0x4000\nmem 0x1008 0x100000010\n",
                "mem 0x2000 0x10000\nrun\n",
            ),
            "get 0 4\nget 0x100 1\nset 0x70 0 4\nset 0x50 0 4\nset 0x64 1 4\nget 0x34 4\n",
        ],
        words: &[
            "run\n",
            "mem ",
            "set ",
            "get ",
            " 4\n",
            " 1\n",
            "0x",
            "0xffffffffffffffff",
            "0xffffffff",
            "0xfff8",
            "0x10000",
            "0x10000000000000",
            "0x400000000",
            "set 0x70 0 4\n",
            "set 0x84 1 4\n",
            "set 0x30 1 4\n",
            "mem 0x2000 0x90000\n",
        ],
    },
    Target {
        name: "fuse",
        check: |input| {
            fuse_input(input);
        },
        corpus: &[
            "",
            // INIT, then a file looked up, opened, read, and released.
            concat!(
                "26 0 w:7 w:31 w:65536 w:4294967295\n1 1 hello.txt\n",
                "14 2 w:0 w:0\n15 0 1 0 w:4096\n18 0 1 0\n",
            ),
            // A directory listed.
            "26 0 w:7 w:31 w:0 w:0\n1 1 dir\n27 2 0\n28 0 1 0 w:4096\n1 2 nested.txt\n",
            // Symlinks read, and followed as directories.
            "1 1 escape\n5 2\n1 2 secret\n1 1 absolute\n5 3\n14 3 w:0 w:0\n",
            // Forgetting, and a write.
            "1 1 hello.txt\n2 2 1\n3 2 0 0\n42 0 w:1 w:0 2 1\n16 2 1 0 w:5 w:0\n",
        ],
        words: &[
            "\n",
            " ",
            "1 ",
            "2 ",
            "3 ",
            "w:0 ",
            "w:2 ",
            "w:65536 ",
            "0xffffffffffffffff ",
            "..",
            ".",
            "/",
            "hello.txt",
            "escape",
            "absolute",
            "dirlink",
            "dir",
            "secret",
            "14 ",
            "15 ",
            "27 ",
            "28 ",
            "1 1 ",
            "5 ",
        ],
    },
    Target {
        name: "fuse-rw",
        check: |input| {
            fuse_rw_input(input);
        },
        corpus: &[
            "",
            // A file made, written, truncated, renamed, linked, and removed.
            concat!(
                "26 0 w:7 w:31 w:65536 w:4294967295\n",
                "35 1 w:66 w:420 w:18 w:0 new.txt\n",
                "16 0 1 0 w:5 w:0 0 w:0 w:0 agent\n",
                "4 2 w:8 w:0 0 2 0 0 0 0 w:0 w:0 w:0 w:0 w:0 w:0 w:0 w:0\n",
                "9 1 w:493 w:18 made\n12 1 3 new.txt moved\n13 3 2 hard\n",
                "6 3 link ../hello.txt\n10 3 link\n10 3 hard\n",
            ),
            // What SPEC.md protects, written to, removed, and replaced.
            concat!(
                "1 1 Agentfile\n14 2 w:1 w:0\n10 1 Agentfile\n",
                "1 1 .git\n1 3 config\n14 4 w:513 w:0\n12 1 3 hello.txt config\n",
                "1 3 hooks\n35 5 w:66 w:493 w:0 w:0 post-merge\n11 1 .git\n",
            ),
            // Locks, and a rename that exchanges.
            concat!(
                "1 1 hello.txt\n14 2 w:2 w:0\n32 0 1 7 0 9223372036854775807 w:1 w:0 w:0 w:0\n",
                "31 0 1 8 0 9223372036854775807 w:1 w:0 w:0 w:0\n25 2 1 w:0 w:0 7\n",
                "45 1 1 w:2 w:0 hello.txt Agentfile\n",
            ),
        ],
        words: &[
            "\n",
            " ",
            "1 ",
            "2 ",
            "3 ",
            "w:0 ",
            "w:1 ",
            "w:2 ",
            "w:66 ",
            "w:493 ",
            "0xffffffffffffffff ",
            "..",
            "/",
            "hello.txt",
            "escape",
            "dirlink",
            "dir",
            "Agentfile",
            "AGENTFILE",
            ".git",
            ".GIT",
            "config",
            "hooks",
            "modules",
            "4 ",
            "6 ",
            "9 ",
            "10 ",
            "11 ",
            "12 ",
            "13 ",
            "16 ",
            "32 ",
            "35 ",
            "45 ",
        ],
    },
    Target {
        name: "git",
        check: |input| {
            git_input(input);
        },
        corpus: &[
            "",
            "78981922613b2afb6025042ff6bd878ac1994e85\n",
            "ref: refs/heads/main\n",
            concat!(
                "# pack-refs with: peeled fully-peeled sorted \n",
                "78981922613b2afb6025042ff6bd878ac1994e85 refs/heads/main\n",
                "78981922613b2afb6025042ff6bd878ac1994e85 refs/tags/v1\n",
                "^78981922613b2afb6025042ff6bd878ac1994e85\n",
            ),
            "blob 4\0four",
            "tree 0\0",
        ],
        words: &[
            "\n",
            " ",
            "\0",
            "\x0c",
            "ref:",
            "ref: ",
            "refs/heads/main",
            "refs/heads/fuzz",
            "refs/heads/",
            "refs/tags/v1",
            "78981922613b2afb6025042ff6bd878ac1994e85",
            "0000000000000000000000000000000000000000",
            "^",
            "# pack-refs with: ",
            "peeled ",
            "sorted ",
            "blob ",
            "commit ",
            "tag ",
            "0",
            "4",
            "99999999999999999999",
            "..",
            ".lock",
            "@{",
        ],
    },
    Target {
        name: "diff",
        check: |input| {
            diff_input(input);
        },
        corpus: &[
            "",
            "a\nb\nc\n\x01a\nc\n",
            "fn x() {\n    c\n}\n\n\x01fn x() {\n    c\n    d\n}\n\nend",
            "\tif y {\n\n}\n\x01\tif y {\n\n\n}\n",
        ],
        words: &[
            "\n",
            "\x01",
            "a\n",
            "b\n",
            "}\n",
            "fn x() {\n",
            "    c\n",
            "\tif y {\n",
            "   \n",
            "\x0b\n",
            "\x0c\n",
            "\0",
            "\r\n",
        ],
    },
    Target {
        name: "net",
        check: |input| {
            net_input(input);
        },
        corpus: &[
            "",
            concat!(
                "NETWORK -\nNETWORK +github.com\nNETWORK -gist.github.com\n",
                "NETWORK +https://codeberg.org/forgejo/forgejo\n",
                "> github.com 100.64.0.1 443 https /torvalds/linux\n",
                "> codeberg.org 100.64.0.2 443 https /forgejo/forgejo/%2e%2E/x\n",
                "> gist.github.com 100.64.0.3 22\n",
            ),
            concat!(
                "NETWORK +\nNETWORK -1.1.1.0/24\nNETWORK +1.1.1.1:443\n",
                "NETWORK -[2606:4700::]/32:443\nNETWORK +[::ffff:10.0.0.0]/104\n",
                "> - ::ffff:1.1.1.1 443\n> one.one.one.one 1.1.1.1 53\n",
                "> - 2606:4700::1 443 http /a?b=%2F\n",
            ),
        ],
        words: &[
            "\n",
            " ",
            "NETWORK ",
            "+",
            "-",
            "> ",
            "- ",
            "github.com",
            "api.github.com",
            "github.com.",
            "https://",
            "http://",
            "https ",
            "http ",
            "/",
            "/jgabor/agent-plus",
            "?",
            "#",
            "%",
            "%2F",
            "%2e",
            "%7E",
            "%3B",
            "%5C",
            ";",
            "\\",
            ".",
            "..",
            ":22",
            ":443",
            " 443 ",
            " 80 ",
            "1.1.1.1",
            "10.0.0.0/8",
            "/0",
            "/32",
            "[::ffff:1.1.1.1]",
            "[2606:4700::]/32",
            "::ffff:1.1.1.1",
        ],
    },
    Target {
        name: "dns",
        check: |input| {
            dns_input(input);
        },
        corpus: &[
            "",
            // An `A` query for `kagi.com`, as a stub resolver sends it.
            "\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x04kagi\x03com\x00\x00\x01\x00\x01",
            // `AAAA` for `api.kagi.com`, with an EDNS record.
            concat!(
                "\x00\x07\x01\x00\x00\x01\x00\x00\x00\x00\x00\x01",
                "\x03api\x04kagi\x03com\x00\x00\x1c\x00\x01",
                "\x00\x00\x29\x04\x00\x00\x00\x00\x00\x00\x00",
            ),
            // `HTTPS` for a name no rule allows.
            "\x00\x08\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x07example\x03com\x00\x00\x41\x00\x01",
        ],
        words: &[
            "\x00",
            "\x01",
            "\x00\x01",
            "\x00\x1c",
            "\x00\x40",
            "\x00\x41",
            "\x00\x10",
            "\x01\x00",
            "\x04kagi\x03com\x00",
            "\x03api",
            "\x08kagi.com",
            "\x3f",
            "\x00\x00\x29",
            "\x7f",
            // A compression pointer to the question's name.
            "\u{c0}\x0c",
            "\u{ff}",
        ],
    },
    Target {
        name: "hpack",
        check: |input| {
            hpack_input(input);
        },
        corpus: &[
            "",
            // The requests of RFC 7541's C.3, C.4 with Huffman coding, and
            // the responses of C.6.
            concat!(
                "\u{82}\u{86}\u{84}A\x0fwww.example.com\u{1100}",
                "\u{82}\u{86}\u{84}\u{be}X\x08no-cache\u{1100}",
                "\u{82}\u{87}\u{85}\u{bf}@\x0acustom-key\x0ccustom-value",
            ),
            concat!(
                "\u{82}\u{86}\u{84}A\u{8c}\u{f1}\u{e3}\u{c2}\u{e5}\u{f2}:k\u{a0}\u{ab}\u{90}\u{f4}\u{ff}\u{1100}",
                "\u{82}\u{86}\u{84}\u{be}X\u{86}\u{a8}\u{eb}\x10d\u{9c}\u{bf}\u{1100}",
                "\u{82}\u{87}\u{85}\u{bf}@\u{88}%\u{a8}I\u{e9}[\u{a9}}\x7f\u{89}%\u{a8}I\u{e9}[\u{b8}\u{e8}\u{b4}\u{bf}",
            ),
            concat!(
                "H\u{82}d\x02X\u{85}\u{ae}\u{c3}w\x1aKa\u{96}\u{d0}z\u{be}\u{94}\x10T\u{d4}D\u{a8} \x05\u{95}\x04\x0b\u{81}f\u{e0}\u{82}\u{a6}-\x1b\u{ff}n\u{91}\u{9d})\u{ad}\x17\x18c\u{c7}\u{8f}\x0b\u{97}\u{c8}\u{e9}\u{ae}\u{82}\u{ae}C\u{d3}\u{1100}",
                "H\u{83}d\x0e\u{ff}\u{c1}\u{c0}\u{bf}\u{1100}",
                "\u{88}\u{c1}a\u{96}\u{d0}z\u{be}\u{94}\x10T\u{d4}D\u{a8} \x05\u{95}\x04\x0b\u{81}f\u{e0}\u{84}\u{a6}-\x1b\u{ff}\u{c0}Z\u{83}\u{9b}\u{d9}\u{ab}w\u{ad}\u{94}\u{e7}\u{82}\x1d\u{d7}\u{f2}\u{e6}\u{c7}\u{b3}5\u{df}\u{df}\u{cd}[9`\u{d5}\u{af}'\x08\x7f6r\u{c1}\u{ab}'\x0f\u{b5})\x1f\u{95}\u{87}1`e\u{c0}\x03\u{ed}N\u{e5}\u{b1}\x06=P\x07",
            ),
            // Updates to 0 and back, a field never indexed, then a limit of 256
            // with its update, and a field indexed.
            "\x20\x3f\u{e1}\x1f\x10\x08password\x06secret\u{200}\x3f\u{e1}\x01\x40\x01a\x01b\u{be}",
        ],
        words: &[
            "\u{80}",
            "\u{82}",
            "\u{be}",
            "\u{bf}",
            "\u{c0}",
            "\u{ff}",
            "\x7f",
            "\x40",
            "\x41",
            "\x00",
            "\x10",
            "\x20",
            "\x3f\u{e1}\x1f",
            "\x0f",
            "\x0a",
            "\u{8c}",
            "\u{100}",
            "\u{200}",
            "\u{1100}",
            "\u{4100}",
        ],
    },
    Target {
        name: "h2-frames",
        check: |input| {
            h2_frames_input(input);
        },
        corpus: &[
            "",
            // A client's preface, SETTINGS and their ACK, a request, a
            // WINDOW_UPDATE, and a PING.
            concat!(
                "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n",
                "\0\0\x06\x04\0\0\0\0\0\0\x03\0\0\0\x64",
                "\0\0\0\x04\x01\0\0\0\0",
                "\0\0\x11\x01\x05\0\0\0\x01\u{82}\u{87}\u{84}A\x0cexample.test",
                "\0\0\x04\x08\0\0\0\0\0\0\x01\0\0",
                "\0\0\x08\x06\0\0\0\0\x0012345678",
            ),
            // A padded HEADERS with a priority and a CONTINUATION, padded
            // DATA, PRIORITY, RST_STREAM, a frame of an unknown type, and
            // GOAWAY.
            concat!(
                "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n",
                "\0\0\0\x04\0\0\0\0\0",
                "\0\0\x0a\x01\x28\0\0\0\x03\x02\0\0\0\x01\x0f\u{82}\u{87}\0\0",
                "\0\0\x0f\x09\x04\0\0\0\x03\u{84}A\x0cexample.test",
                "\0\0\x06\0\x09\0\0\0\x03\x03hi\0\0\0",
                "\0\0\x05\x02\0\0\0\0\x05\u{80}\0\0\x03\x10",
                "\0\0\x04\x03\0\0\0\0\x03\0\0\0\x08",
                "\0\0\x02\u{fa}\0\0\0\0\0ok",
                "\0\0\x08\x07\0\0\0\0\0\0\0\0\x03\0\0\0\0",
            ),
            // A server's SETTINGS, a PUSH_PROMISE, and a response.
            concat!(
                "\0\0\x06\x04\0\0\0\0\0\0\x02\0\0\0\0",
                "\0\0\x15\x05\x04\0\0\0\x01\0\0\0\x02\u{82}\u{87}\u{84}A\x0cexample.test",
                "\0\0\x01\x01\x04\0\0\0\x01\u{88}",
            ),
            // A client's SETTINGS_HEADER_TABLE_SIZE and
            // SETTINGS_MAX_FRAME_SIZE, their ACK, and a request whose block
            // starts with the table's new size.
            concat!(
                "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n",
                "\0\0\x0c\x04\0\0\0\0\0\0\x01\0\0\0\0\0\x05\0\0\x40\x01",
                "\0\0\0\x04\x01\0\0\0\0",
                "\0\0\x12\x01\x05\0\0\0\x01\x20\u{82}\u{87}\u{84}A\x0cexample.test",
            ),
        ],
        words: &[
            "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n",
            "\0\0\0\x04\0\0\0\0\0",
            "\0\0\0\x04\x01\0\0\0\0",
            "\0\0\x08\x06\0\0\0\0\0",
            "\0\0\x04\x08\0\0\0\0\0",
            "\0\0\x01\x01\x04\0\0\0\x01",
            "\0\0\x01\x01\0\0\0\0\x01",
            "\0\0\x01\x09\x04\0\0\0\x01",
            "\0\0\0\0\x01\0\0\0\x01",
            "\0\x02\0\0\0\x01",
            "\0\x04\u{80}\0\0\0",
            "\0\x05\0\0\x40\0",
            "\0\0\0\0",
            "\x7f\u{ff}\u{ff}\u{ff}",
            "\0",
            "\x01",
            "\x04",
            "\x08",
            "\x09",
            "\x20",
            "\x28",
            "\u{80}",
            "\u{82}",
            "\u{88}",
            "\u{be}",
            "\u{ff}",
        ],
    },
    Target {
        name: "name-check",
        check: |input| {
            name_check_input(input);
        },
        corpus: &[
            "",
            // A TLS client hello for `host.ap.internal`, with only the
            // extensions a hello must have.
            HELLO,
            "GET / HTTP/1.1\r\nHost: host.ap.internal\r\n\r\nGET /b HTTP/1.1\r\nhost: HOST.ap.internal.\r\n\r\n",
            concat!(
                "POST / HTTP/1.1\r\nHost: host.ap.internal\r\nTransfer-Encoding: chunked\r\n\r\n",
                "3;x\r\nabc\r\n0\r\nT: 1\r\n\r\n",
                "PUT / HTTP/1.1\r\nHost: host.ap.internal:80\r\nContent-Length: 3\r\n\r\nabc",
            ),
            "M-SEARCH * HTTP/1.1\r\nHost: host.ap.internal\r\nMan: x\r\n\r\n",
            "SSH-2.0-OpenSSH_9.9\r\n",
        ],
        words: &[
            "\x16\x03\x01",
            "\x00\x00",
            "\x10host.ap.internal",
            "\x0bexample.com",
            "GET ",
            "CONNECT ",
            " HTTP/1.1\r\n",
            " HTTP/2.0\r\n",
            "Host: host.ap.internal\r\n",
            "Host: example.com\r\n",
            "Content-Length: 5\r\n",
            "Transfer-Encoding: chunked\r\n",
            "Upgrade: websocket\r\n",
            "\r\n",
            "\n",
            " \t",
            "0\r\n\r\n",
            "ff\r\n",
            "\u{7f}",
        ],
    },
    Target {
        name: "request-check",
        check: |input| {
            request_check_input(input);
        },
        corpus: &[
            "",
            "GET /allowed HTTP/1.1\r\nHost: host.ap.internal\r\n\r\nGET /allowed/b?c HTTP/1.1\r\nHost: host.ap.internal:443\r\n\r\n",
            concat!(
                "POST /allowed/a HTTP/1.1\r\nHost: host.ap.internal\r\nContent-Length: 5\r\n\r\nGET /",
                "PUT /allowed/%7Eb HTTP/1.1\r\nHost: host.ap.internal\r\nTransfer-Encoding: chunked\r\n\r\n",
                "3\r\nabc\r\n0\r\n\r\n",
            ),
        ],
        words: &[
            "GET ",
            "POST ",
            "/allowed",
            "/denied",
            "/allowed/../",
            "/./",
            "%2F",
            "%7E",
            "%",
            "?",
            "*",
            " HTTP/1.1\r\n",
            "Host: host.ap.internal\r\n",
            "Host: example.com\r\n",
            "Content-Length: 5\r\n",
            "Transfer-Encoding: chunked\r\n",
            "\r\n",
            "SSH-2.0-x\r\n",
            "\x16\x03\x01",
        ],
    },
    Target {
        name: "frames",
        check: |input| {
            frames_input(input);
        },
        corpus: &[
            "",
            arp_request!(),
            // A SYN over IPv4, taken, then a second later a datagram, taken.
            concat!(
                arp_request!(),
                "\u{100}",
                to_stack_v4!(),
                "E\0\0,\0\x01\0\0@\x068\u{e2}\x0a\0\x02\x0f]\u{b8}\u{d8}\x22",
                "\u{9c}@\x01\u{bb}\0\0\x03\u{e8}\0\0\0\0`\x02\u{fa}\u{f0}\u{b9}h\0\0",
                "\x02\x04\x05\u{b4}",
                "\u{3f80}",
                to_stack_v4!(),
                "E\0\0\x1e\0\x01\0\0@\x11l\u{be}\x0a\0\x02\x0f\x01\x01\x01\x01",
                "\u{9c}A\x005\0\x0a\u{ec}\u{e9}",
                "hi",
            ),
            // A SYN over IPv6, held, then a datagram, refused, and the SYN
            // released, taken.
            concat!(
                neighbor_solicitation!(),
                "\u{100}",
                to_stack_v6!(),
                "`\0\0\0\0\x18\x06@",
                "\u{fd}ap\0\0\0\0\0\0\0\0\0\0\0\0\x15&\x06G\0\0\0\0\0\0\0\0\0\0\0\x11\x11",
                "\u{9c}B\x01\u{bb}\0\0\x03\u{e8}\0\0\0\0`\x02\u{fa}\u{f0}\x0f\u{c2}\0\0",
                "\x02\x04\x05\u{b4}",
                "\u{102}",
                to_stack_v6!(),
                "`\0\0\0\0\x0a\x11@",
                "\u{fd}ap\0\0\0\0\0\0\0\0\0\0\0\0\x15&\x06G\0\0\0\0\0\0\0\0\0\0\0\x11\x11",
                "\u{9c}C\x005\0\x0a\x0fj",
                "hi",
                "\u{10d}",
            ),
            // A SYN behind a hop-by-hop header that holds padding, refused.
            concat!(
                neighbor_solicitation!(),
                "\u{100}",
                to_stack_v6!(),
                "`\0\0\0\0 \0@",
                "\u{fd}ap\0\0\0\0\0\0\0\0\0\0\0\0\x15&\x06G\0\0\0\0\0\0\0\0\0\0\0\x11\x11",
                "\x06\0\x01\x04\0\0\0\0",
                "\u{9c}D\x01\u{bb}\0\0\x03\u{e8}\0\0\0\0`\x02\u{fa}\u{f0}\x0f\u{c0}\0\0",
                "\x02\x04\x05\u{b4}",
                "\u{101}",
            ),
            // A SYN behind a hop-by-hop header that holds an option smoltcp
            // discards the packet for, unasked.
            concat!(
                to_stack_v6!(),
                "`\0\0\0\0 \0@",
                "\u{fd}ap\0\0\0\0\0\0\0\0\0\0\0\0\x15&\x06G\0\0\0\0\0\0\0\0\0\0\0\x11\x11",
                "\x06\0\x40\x04\0\0\0\0",
                "\u{9c}D\x01\u{bb}\0\0\x03\u{e8}\0\0\0\0`\x02\u{fa}\u{f0}\x0f\u{c0}\0\0",
                "\x02\x04\x05\u{b4}",
            ),
            // The first fragment of a datagram.
            concat!(
                to_stack_v4!(),
                "E\0\0$\0\x01 \0@\x11L\u{b8}\x0a\0\x02\x0f\x01\x01\x01\x01",
                "\u{9c}E\x005\0\x10\u{84}n",
                "12345678",
            ),
            // A SYN to another MAC address.
            concat!(
                "\x02ap\0\0\u{99}\x02ap\0\0\x0f\x08\0",
                "E\0\0,\0\x01\0\0@\x068\u{e2}\x0a\0\x02\x0f]\u{b8}\u{d8}\x22",
                "\u{9c}F\x01\u{bb}\0\0\x03\u{e8}\0\0\0\0`\x02\u{fa}\u{f0}\u{b9}b\0\0",
                "\x02\x04\x05\u{b4}",
            ),
            // Truncated headers: Ethernet, ARP, IPv4, IPv6, hop-by-hop, TCP,
            // and UDP.
            concat!(
                "\x02ap\0\0\x02\x02ap\0",
                "\u{100}",
                "\u{ff}\u{ff}\u{ff}\u{ff}\u{ff}\u{ff}\x02ap\0\0\x0f\x08\x06",
                "\0\x01\x08\0\x06\x04\0\x01\x02ap\0",
                "\u{100}",
                to_stack_v4!(),
                "E\0\0,\0\x01\0\0@\x068\u{e2}",
                "\u{100}",
                to_stack_v6!(),
                "`\0\0\0\0\x18\x06@\u{fd}ap\0\0\0\0\0\0\0\0\0",
                "\u{100}",
                to_stack_v6!(),
                "`\0\0\0\0\x04\0@",
                "\u{fd}ap\0\0\0\0\0\0\0\0\0\0\0\0\x15&\x06G\0\0\0\0\0\0\0\0\0\0\0\x11\x11",
                "\x06\0\x01\x04",
                "\u{100}",
                to_stack_v4!(),
                "E\0\0\x1e\0\x01\0\0@\x068\u{f0}\x0a\0\x02\x0f]\u{b8}\u{d8}\x22",
                "\u{9c}G\x01\u{bb}\0\0\x03\u{e8}\0\0",
                "\u{100}",
                to_stack_v4!(),
                "E\0\0\x18\0\x01\0\0@\x11l\u{c4}\x0a\0\x02\x0f\x01\x01\x01\x01",
                "\u{9c}H\x005",
            ),
        ],
        words: &[
            // Endings: a take, a refusal, a hold, a release taken, a release
            // refused, a second, and ten.
            "\u{100}",
            "\u{101}",
            "\u{102}",
            "\u{10c}",
            "\u{104}",
            "\u{3f80}",
            "\u{27200}",
            "\x02ap\0\0\x02\x02ap\0\0\x0f",
            "\u{ff}\u{ff}\u{ff}\u{ff}\u{ff}\u{ff}",
            "\x08\0",
            "\x08\x06",
            "\u{86}\u{dd}",
            "E\0",
            "`\0\0\0",
            "\x06",
            "\x11",
            "\0",
            "\x01",
            "\x02",
            "\x03",
            "\x10",
            "\x12",
            " \0",
            "\u{ff}",
        ],
    },
    Target {
        name: "http2-check",
        check: |input| {
            http2_check_input(input);
        },
        corpus: &[
            "",
            // SETTINGS and an ACK, a GET, and a POST whose body has the
            // length it gives.
            concat!(
                preface!(),
                "\0\0\0\x04\0\0\0\0\0",
                "\0\0\0\x04\x01\0\0\0\0",
                "\0\0\x20\x01\x05\0\0\0\x01\u{82}\u{87}\x41\x10host.ap.internal\x04\x0a/allowed/a",
                "\0\0\x13\x01\x04\0\0\0\x03\u{83}\u{87}\u{be}\x04\x0a/allowed/b\x0f\x0d\x013",
                "\0\0\x03\0\x01\0\0\0\x03abc",
            ),
            // A request named by `Host`, whose body comes in padded DATA
            // and in plain DATA, around a WINDOW_UPDATE and a PING, and
            // ends with trailers.
            concat!(
                preface!(),
                "\0\0\x06\x04\0\0\0\0\0\0\x04\0\x01\0\0",
                "\0\0\x21\x01\x04\0\0\0\x01\u{83}\u{87}\x04\x0a/allowed/c\x0f\x17\x10host.ap.internal",
                "\0\0\x05\0\x08\0\0\0\x01\x02ab\0\0",
                "\0\0\x04\x08\0\0\0\0\0\0\0\0\x01",
                "\0\0\x08\x06\0\0\0\0\012345678",
                "\0\0\x02\0\0\0\0\0\x01cd",
                "\0\0\x05\x01\x05\0\0\0\x01\0\x01t\x011",
            ),
            // A request the guest resets after some of its body, a
            // PRIORITY, a request in HEADERS and CONTINUATION, and GOAWAY.
            concat!(
                preface!(),
                "\0\0\0\x04\0\0\0\0\0",
                "\0\0\x20\x01\x04\0\0\0\x01\u{83}\u{87}\x41\x10host.ap.internal\x04\x0a/allowed/d",
                "\0\0\x01\0\0\0\0\0\x01x",
                "\0\0\x04\x03\0\0\0\0\x01\0\0\0\x08",
                "\0\0\x05\x02\0\0\0\0\x03\0\0\0\x01\x0f",
                "\0\0\x03\x01\x01\0\0\0\x03\u{82}\u{87}\u{be}",
                "\0\0\x0c\x09\x04\0\0\0\x03\x04\x0a/allowed/e",
                "\0\0\x08\x07\0\0\0\0\0\0\0\0\x03\0\0\0\0",
            ),
            // A request the rules allow, one they deny, and one that never
            // passes.
            concat!(
                preface!(),
                "\0\0\0\x04\0\0\0\0\0",
                "\0\0\x20\x01\x05\0\0\0\x01\u{82}\u{87}\x41\x10host.ap.internal\x04\x0a/allowed/a",
                "\0\0\x0c\x01\x05\0\0\0\x03\u{82}\u{87}\u{be}\x04\x07/denied",
                "\0\0\x0f\x01\x05\0\0\0\x05\u{82}\u{87}\u{be}\x04\x0a/allowed/f",
            ),
        ],
        words: &[
            preface!(),
            "\0\0\0\x04\0\0\0\0\0",
            "\0\0\0\x04\x01\0\0\0\0",
            "\0\0\x0f\x01\x05\0\0\0\x05\u{82}\u{87}\u{be}\x04\x0a/allowed/g",
            "\0\0\x20\x01\x05\0\0\0\x07\u{82}\u{87}\x41\x10host.ap.internal\x04\x0a/allowed/h",
            "\0\0\x03\0\x01\0\0\0\x03abc",
            "\0\0\x04\x03\0\0\0\0\x03\0\0\0\x08",
            "\0\0\x04\x08\0\0\0\0\x03\0\0\0\x01",
            "\0\0",
            "\x01\x04\0\0\0",
            "\x01\x05\0\0\0",
            "\0\x01\0\0\0",
            "\x09\x04\0\0\0",
            "\x01\x25\0\0\0",
            "\x01\x0d\0\0\0",
            "\u{82}",
            "\u{83}",
            "\u{84}",
            "\u{86}",
            "\u{87}",
            "\u{be}",
            "\x41\x10host.ap.internal",
            "\x41\x0bexample.com",
            "\x41\x14host.ap.internal:443",
            "\x41\x11host.ap.internal.",
            "\x0f\x17\x10host.ap.internal",
            "\x04\x0a/allowed/x",
            "\x04\x07/denied",
            "\x04\x0a/allowed/<",
            "\x0f\x0d\x013",
            "\x0f\x0d\x010",
            "\0\x02te\x08trailers",
            "\x20",
            "/allowed",
            "/../",
            "#",
            "?",
            "%2F",
            "\0",
            "\x01",
            "\x08",
            "\u{ff}",
        ],
    },
    Target {
        name: "skill",
        check: |input| {
            skill_input(input);
        },
        corpus: &[
            "",
            "name: fuzz\ndescription: Does fuzz things.\n",
            concat!(
                "name: fuzz\n",
                "description: >\n  Folded\n  lines.\n",
                "license: Apache-2.0\n",
                "compatibility: Requires git\n",
                "metadata:\n  author: example-org\n  version: \"1.0\"\n",
                "allowed-tools: Bash(git:*) Read\n",
            ),
            concat!(
                "name: 'fuzz'\n",
                "description: |\n  Kept\n",
                "hooks:\n  PreToolUse:\n    - matcher: Bash\n      hooks: [{type: command}]\n",
                "? [a, b]\n: c\n",
                "x: &a v\ny: *a\n",
                "metadata: {a: 1, b: true}\n",
            ),
        ],
        words: &[
            "\n",
            " ",
            "  ",
            "\t",
            ":",
            ": ",
            "- ",
            "? ",
            "#",
            "'",
            "\"",
            "|",
            ">",
            "|-",
            ">+",
            "[",
            "]",
            "{",
            "}",
            ",",
            "&a ",
            "*a",
            "!!str ",
            "!x ",
            "%YAML 1.2\n",
            "---",
            "...",
            "~",
            "null",
            "\r\n",
            "\u{feff}",
            "name",
            "description",
            "license",
            "compatibility",
            "metadata",
            "allowed-tools",
            "fuzz",
            "-fuzz",
            "fuzz--x",
        ],
    },
    Target {
        name: "mcp",
        check: |input| {
            mcp_input(input);
        },
        corpus: &[
            "",
            include_str!("../../extensions/tests/mcp/agent-plugins-servers.json"),
            include_str!("../../extensions/tests/mcp/agent-plugins-expansion.json"),
            include_str!("../../extensions/tests/mcp/agent-plugins-paths.json"),
            include_str!("../../extensions/tests/mcp/codex-auth.json"),
            include_str!("../../extensions/tests/mcp/claude-code-plugin.json"),
            include_str!("../../extensions/tests/mcp/claude-code-project.json"),
            include_str!("../../extensions/tests/mcp/codex-plugin.json"),
            r#"{"mcpServers": {
                "notes": {"url": "https://example.com/mcp", "http_headers": {"X-Tenant": "t"},
                          "headers": {"X-Other": "o"}, "command": null},
                "tools": {"command": "./bin/tools", "args": null, "cwd": "bin",
                          "env": {"MODE": "fast"}, "oauth": {}}
            }}"#,
        ],
        words: &[
            "{",
            "}",
            "[",
            "]",
            ",",
            ":",
            "\"",
            "\\u0000",
            "\\ud800",
            "null",
            "1e9",
            "\"$schema\"",
            "\"https://agent-plugins.org/schemas/1.0.0/mcp.schema.json\"",
            "\"mcpServers\"",
            "\"type\"",
            "\"stdio\"",
            "\"streamable-http\"",
            "\"http\"",
            "\"sse\"",
            "\"ws\"",
            "\"command\"",
            "\"args\"",
            "\"env\"",
            "\"cwd\"",
            "\"url\"",
            "\"headers\"",
            "\"http_headers\"",
            "\"streamable_http\"",
            "\"oauth\"",
            "\"extensions\"",
            "\"PLUGIN_ROOT\"",
            "${PLUGIN_ROOT}",
            "${PLUGIN_DATA}",
            "./",
            "../",
            "http://",
            "https://",
            "localhost",
            "127.0.0.1",
            "[::1]",
            "@",
            "#",
        ],
    },
    Target {
        name: "plugin",
        check: |input| {
            plugin_input(input);
        },
        corpus: &[
            "",
            include_str!("../../extensions/tests/plugin/agent-plugins-minimal.json"),
            include_str!("../../extensions/tests/plugin/agent-plugins-full.json"),
            include_str!("../../extensions/tests/plugin/agent-plugins-extensions.json"),
            include_str!("../../extensions/tests/plugin/codex-first-plugin.json"),
            include_str!("../../extensions/tests/plugin/codex-openai.json"),
            include_str!("../../extensions/tests/plugin/codex-hooks.json"),
            include_str!("../../extensions/tests/plugin/codex-notes-plugin.json"),
            include_str!("../../extensions/tests/plugin/codex-notes-legacy.json"),
            include_str!("../../extensions/tests/plugin/claude-code-deploy-tools.json"),
        ],
        words: &[
            "{",
            "}",
            "[",
            "]",
            ",",
            ":",
            "\"",
            "\\u0000",
            "null",
            "\"$schema\"",
            "\"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json\"",
            "\"name\"",
            "\"author\"",
            "\"keywords\"",
            "\"extensions\"",
            "\"com.openai\"",
            "\"skills\"",
            "\"commands\"",
            "\"agents\"",
            "\"hooks\"",
            "\"mcpServers\"",
            "\"source\"",
            "\"content\"",
            "\"allowedTools\"",
            "\"command\"",
            "\".\"",
            "\"./\"",
            "\"./skills/\"",
            "\"./commands/status.md\"",
            "\"./agents/reviewer.md\"",
            "\"./hooks/hooks.json\"",
            "\"./.mcp.json\"",
            "\"./x.mcpb\"",
            "../",
            "--",
            "..",
        ],
    },
    Target {
        name: "json",
        check: |input| {
            json_input(input);
        },
        corpus: &[
            "",
            "{}",
            "[1,-0,0.5,-1.25e+3,6E-2,1e400,12345678901234567890123456789]",
            "{\"a\":1,\"a\":[true,false,null],\"b\":{\"a\":\"x\"}}",
            " \t\r\n\"\\\"\\\\\\/\\b\\f\\n\\r\\t\\u00e9\\ud83e\\udd80\u{7f}é🦀\" ",
            concat!(four!(four!(four!("["))), four!(four!(four!("]")))),
            include_str!("../../extensions/tests/mcp/agent-plugins-servers.json"),
            include_str!("../../extensions/tests/plugin/agent-plugins-full.json"),
        ],
        words: &[
            "{",
            "}",
            "[",
            "]",
            ",",
            ":",
            "\"",
            "\\",
            "\\u",
            "\\u0000",
            "\\ud800",
            "\\udc00",
            "\\ud83e\\udd80",
            "\\/",
            "\\b",
            "null",
            "true",
            "false",
            "-",
            "0",
            "01",
            ".",
            "e",
            "E+",
            "1e400",
            "\"a\":",
            "\u{7f}",
            "\u{feff}",
            "\u{2028}",
        ],
    },
    Target {
        name: "open",
        check: |input| {
            open_input(input);
        },
        corpus: &[
            "",
            "https://example.com",
            "https://user@example.com:8443/sign-in?code=1&state=$(x)#done",
            "https://[::1]:8443/callback",
            "http://localhost:1455/auth/callback",
            "-https://example.com",
            "https://example.com/\x1b]52;c;cHduZWQ=\x07",
        ],
        words: &[
            "https://", "http://", "HTTPS://", "file:", "-", "--", "@", ":", ":443", "[", "]",
            "::1", "/", "?", "#", "%", "%zz", "\"", "\\", "\x1b", "\u{9b}", "\u{202e}", "\u{7f}",
        ],
    },
    Target {
        name: "callback",
        check: |input| {
            callback_input(input);
        },
        corpus: &[
            "",
            "https://a.example/?redirect_uri=http://localhost:1455/auth/callback",
            "https://a.example/oauth/authorize?client_id=x&redirect_uri=http%3A%2F%2F127.0.0.1%3A54545%2Fcallback&state=s",
            "https://a.example/?redirect%5Furi=HTTP://LocalHost:1/#x",
            "https://a.example/#?redirect_uri=http://localhost:1/",
            "https://a.example/?redirect_uri=http://a@localhost:1@b:2/",
            "\x02\x01",
        ],
        words: &[
            "redirect_uri=",
            "redirect%5Furi=",
            "http://",
            "HTTP://",
            "https://",
            "localhost",
            "127.0.0.1",
            "[::1]",
            "%3A",
            "%2F",
            "%3a",
            "%25",
            "%",
            ":",
            "/",
            "?",
            "#",
            "&",
            "=",
            "@",
            "+",
            "65535",
            "65536",
            "0",
            "00",
        ],
    },
    Target {
        name: "h2-streams",
        check: |input| {
            h2_streams_input(input);
        },
        corpus: &[
            "",
            // A client's SETTINGS_INITIAL_WINDOW_SIZE of 100, and a request
            // with a body. The server sends 100 bytes of its response, the
            // client gives the stream 100 more, and the server sends them
            // and ends the stream.
            concat!(
                preface!(),
                "\0\0\x06\x04\0\0\0\0\0\0\x04\0\0\0\x64",
                "\0\0\x11\x01\x04\0\0\0\x01\u{82}\u{87}\u{84}A\x0cexample.test",
                "\0\0\x05\0\x01\0\0\0\x01hello",
                "\u{5b0}",
                "\0\0\x04\x08\0\0\0\0\x01\0\0\0\x64",
                "\u{5b0}\u{101}",
            ),
            // The server's SETTINGS_INITIAL_WINDOW_SIZE of 16 and
            // SETTINGS_MAX_CONCURRENT_STREAMS of 1, and the client's ACKs.
            // A request whose 16 bytes of DATA the server consumes and
            // gives back, a second request it refuses, and 17 bytes past
            // the window.
            concat!(
                "\u{11b}\u{10a}",
                preface!(),
                "\0\0\0\x04\0\0\0\0\0",
                "\0\0\0\x04\x01\0\0\0\0",
                "\0\0\0\x04\x01\0\0\0\0",
                "\0\0\x11\x01\x04\0\0\0\x01\u{82}\u{87}\u{84}A\x0cexample.test",
                "\0\0\x10\0\0\0\0\0\x010123456789abcdef",
                "\u{165}",
                "\0\0\x11\x01\x04\0\0\0\x03\u{82}\u{87}\u{84}A\x0cexample.test",
                "\0\0\x11\0\0\0\0\0\x010123456789abcdefg",
            ),
            // A request with half the connection's window of DATA, which
            // the server holds, then consumes and gives back to the
            // connection and the stream, and a response that takes the
            // whole window.
            concat!(
                preface!(),
                "\0\0\0\x04\0\0\0\0\0",
                "\0\0\x11\x01\x04\0\0\0\x01\u{82}\u{87}\u{84}A\x0cexample.test",
                longest_data!(),
                longest_data!(),
                "\u{f3b25}\u{600fa}",
            ),
            // Two requests with DATA the server holds. The client resets
            // the first and ends the second, and the server consumes both,
            // which gives the connection its window back, so a third
            // request can send that much. The server responds on the
            // second, not the newest, and ends it.
            concat!(
                preface!(),
                "\0\0\0\x04\0\0\0\0\0",
                "\0\0\x11\x01\x04\0\0\0\x01\u{82}\u{87}\u{84}A\x0cexample.test",
                "\0\0\x11\x01\x04\0\0\0\x03\u{82}\u{87}\u{84}A\x0cexample.test",
                longest_data!(),
                longest_data!("\x01", "\x03"),
                "\0\0\x04\x03\0\0\0\0\x01\0\0\0\x08",
                "\u{f3b25}\u{f3b2b}",
                "\0\0\x11\x01\x04\0\0\0\x05\u{82}\u{87}\u{84}A\x0cexample.test",
                longest_data!("\0", "\x05"),
                longest_data!("\0", "\x05"),
                "\u{118}\u{107}",
            ),
        ],
        words: &[
            preface!(),
            "\0\0\0\x04\0\0\0\0\0",
            "\0\0\0\x04\x01\0\0\0\0",
            "\0\0\x06\x04\0\0\0\0\0\0\x04\0\0\0\0",
            "\0\0\x06\x04\0\0\0\0\0\0\x04\x7f\u{ff}\u{ff}\u{ff}",
            "\0\0\x11\x01\x04\0\0\0\x01\u{82}\u{87}\u{84}A\x0cexample.test",
            "\0\0\x11\x01\x05\0\0\0\x03\u{82}\u{87}\u{84}A\x0cexample.test",
            "\0\0\x01\0\0\0\0\0\x01",
            "\0\0\x01\0\x01\0\0\0\x01",
            "\0\0\x04\0\x08\0\0\0\x01",
            "\0\0\x04\x08\0\0\0\0\0",
            "\0\0\x04\x08\0\0\0\0\x01",
            "\0\0\x04\x03\0\0\0\0\x01\0\0\0\x08",
            "\x7f\u{ff}\u{ff}\u{ff}",
            "\0\0\0\0",
            "\0\x01\0\0",
            "\x01",
            "\x03",
            // DATA from the server of 0 bytes, 1, and 65535, the end of
            // the first stream, its reset, an initial window of 0, 1, and
            // 2^31-1, at most 0 or 1 streams, and consuming 1 byte, or all
            // the first stream holds while the client has opened at most 12.
            "\u{100}",
            "\u{106}",
            "\u{600fa}",
            "\u{101}",
            "\u{102}",
            "\u{103}",
            "\u{109}",
            "\u{43f21}",
            "\u{104}",
            "\u{10a}",
            "\u{10b}",
            "\u{f3b25}",
        ],
    },
    Target {
        name: "session",
        check: |input| {
            session_input(input);
        },
        corpus: &[
            "",
            concat!(
                r#"{"type":"file-history-snapshot","messageId":"x","snapshot":{},"isSnapshotUpdate":false}"#,
                "\n",
                r#"{"parentUuid":null,"isSidechain":false,"type":"user","message":{"role":"user","content":"hi"},"uuid":"9a8b7c6d-0000-4000-8000-000000000001","timestamp":"2026-12-01T10:00:00.000Z","cwd":"/home/agent/project","sessionId":"0b5c3a52-8f4e-4c41-9d1e-6f0a2b7c9e13","version":"2.1.323"}"#,
                "\n",
                r#"{"parentUuid":"9a8b7c6d-0000-4000-8000-000000000001","type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"hello"}]},"cwd":"/home/agent/project","sessionId":"0b5c3a52-8f4e-4c41-9d1e-6f0a2b7c9e13"}"#,
                "\n",
            ),
            concat!(
                r#"{"timestamp":"2026-12-01T10:00:00.000Z","type":"session_meta","payload":{"id":"0b5c3a52-8f4e-4c41-9d1e-6f0a2b7c9e13","timestamp":"2026-12-01T10:00:00.000Z","cwd":"/home/agent/project","originator":"codex_exec","cli_version":"0.172.0","source":"exec","model_provider":"openai","base_instructions":{"text":"You are Codex."}}}"#,
                "\n",
                r#"{"timestamp":"2026-12-01T10:00:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#,
                "\n",
            ),
        ],
        words: &[
            "{",
            "}",
            "[",
            "]",
            ",",
            ":",
            "\"",
            "\n",
            "\\u0000",
            "null",
            "\"type\"",
            "\"user\"",
            "\"assistant\"",
            "\"session_meta\"",
            "\"sessionId\"",
            "\"cwd\"",
            "\"payload\"",
            "\"id\"",
            "\"source\"",
            "\"cli\"",
            "{\"subagent\":{}}",
            "\"0b5c3a52-8f4e-4c41-9d1e-6f0a2b7c9e13\"",
            "\"/home/agent/project\"",
            "\"/home/agent\"",
        ],
    },
    Target {
        name: "display",
        check: |input| {
            display_input(input);
        },
        corpus: &[
            "",
            // Asks for the display's information.
            concat!(
                "mem 0x4000 0x100\nmem 0x1000 0x4000\nmem 0x1008 0x1000100000018\n",
                "mem 0x1010 0x8000\nmem 0x1018 0x200000198\nmem 0x2000 0x10000\n",
                "set 0x38 16 4\nset 0x80 0x1000 4\nset 0x90 0x2000 4\nset 0xa0 0x3000 4\n",
                "set 0x44 1 4\nset 0x70 4 4\nset 0x50 0 4\n",
            ),
            // Creates a resource of 4 by 4 pixels, backs it, shows it,
            // transfers it, and flushes it.
            concat!(
                "mem 0x4000 0x101\nmem 0x4018 0x200000001\nmem 0x4020 0x400000004\n",
                "mem 0x1000 0x4000\nmem 0x1008 0x1000100000028\n",
                "mem 0x1010 0x8000\nmem 0x1018 0x200000018\n",
                "mem 0x4100 0x106\nmem 0x4118 0x100000001\nmem 0x4120 0x9000\n",
                "mem 0x4128 0x40\nmem 0x1020 0x4100\nmem 0x1028 0x3000100000030\n",
                "mem 0x1030 0x8040\nmem 0x1038 0x200000018\n",
                "mem 0x4200 0x103\nmem 0x4220 0x400000004\nmem 0x4228 0x100000000\n",
                "mem 0x1040 0x4200\nmem 0x1048 0x5000100000030\n",
                "mem 0x1050 0x8080\nmem 0x1058 0x200000018\n",
                "mem 0x4300 0x105\nmem 0x4320 0x400000004\nmem 0x4330 0x1\n",
                "mem 0x1060 0x4300\nmem 0x1068 0x7000100000038\n",
                "mem 0x1070 0x80c0\nmem 0x1078 0x200000018\n",
                "mem 0x4400 0x104\nmem 0x4420 0x400000004\nmem 0x4428 0x1\n",
                "mem 0x1080 0x4400\nmem 0x1088 0x9000100000030\n",
                "mem 0x1090 0x8100\nmem 0x1098 0x200000018\n",
                "mem 0x2000 0x2000000050000\nmem 0x2008 0x800060004\n",
                "mem 0x9000 0xff00ff00ff00ff\n",
                "set 0x38 16 4\nset 0x80 0x1000 4\nset 0x90 0x2000 4\nset 0xa0 0x3000 4\n",
                "set 0x44 1 4\nset 0x70 4 4\nset 0x50 0 4\n",
            ),
            // Creates a 100x1 off-scanout resource carrying an `APMHINT1`
            // motion-hint payload, backs it, and transfers it to the host.
            concat!(
                "mem 0x4000 0x101\nmem 0x4018 0x200000001\nmem 0x4020 0x100000064\n",
                "mem 0x1000 0x4000\nmem 0x1008 0x1000100000028\n",
                "mem 0x1010 0x8000\nmem 0x1018 0x200000018\n",
                "mem 0x4100 0x106\nmem 0x4118 0x100000001\nmem 0x4120 0x9000\n",
                "mem 0x4128 0x190\nmem 0x1020 0x4100\nmem 0x1028 0x3000100000030\n",
                "mem 0x1030 0x8040\nmem 0x1038 0x200000018\n",
                "mem 0x4200 0x105\nmem 0x4220 0x100000064\nmem 0x4230 0x1\n",
                "mem 0x1040 0x4200\nmem 0x1048 0x5000100000038\n",
                "mem 0x1050 0x8080\nmem 0x1058 0x200000018\n",
                "mem 0x2000 0x2000000030000\nmem 0x2008 0x4\n",
                "mem 0x9000 0x31544e49484d5041\nmem 0x9008 0x1\n",
                "mem 0x9010 0x4000000080\nmem 0x9018 0x10000000200\nmem 0x9020 0xfffffff000000000\n",
                "set 0x38 16 4\nset 0x80 0x1000 4\nset 0x90 0x2000 4\nset 0xa0 0x3000 4\n",
                "set 0x44 1 4\nset 0x70 4 4\nset 0x50 0 4\n",
            ),
        ],
        words: &[
            "mem ",
            "set ",
            "0x31544e49484d5041",
            "get ",
            " 4\n",
            "0x",
            "0xffffffff",
            "0xffffffffffffffff",
            "0x10000",
            "0x100",
            "0x101",
            "0x102",
            "0x103",
            "0x104",
            "0x105",
            "0x106",
            "0x107",
            "0x200000001",
            "0x400000004",
            "0x100000000",
            "set 0x50 0 4\n",
            "set 0x50 1 4\n",
            "set 0x70 0 4\n",
            "set 0x30 1 4\n",
        ],
    },
    Target {
        name: "input",
        check: |input| {
            input_input(input);
        },
        corpus: &[
            "",
            // Asks the device's name, and the range of its X axis.
            concat!(
                "set 0x100 0x1 1\nget 0x102 1\nget 0x108 8\n",
                "set 0x100 0x12 1\nset 0x101 0 1\nget 0x102 1\nget 0x10c 4\n",
            ),
            // Sends a chain of status, which the device takes and ignores.
            concat!(
                "mem 0x1000 0x4000\nmem 0x1008 0x8\nmem 0x2000 0x10000\n",
                "set 0x30 1 4\nset 0x38 16 4\nset 0x80 0x1000 4\nset 0x90 0x2000 4\n",
                "set 0xa0 0x3000 4\nset 0x44 1 4\nset 0x70 4 4\nset 0x50 1 4\n",
            ),
            // Offers a buffer for an event, which the host's events fill.
            concat!(
                "mem 0x1000 0x4000\nmem 0x1008 0x200000008\nmem 0x2000 0x10000\n",
                "set 0x38 16 4\nset 0x80 0x1000 4\nset 0x90 0x2000 4\n",
                "set 0xa0 0x3000 4\nset 0x44 1 4\nset 0x70 4 4\nset 0x50 0 4\nrun\n",
            ),
        ],
        words: &[
            "mem ",
            "set ",
            "get ",
            "run\n",
            " 1\n",
            " 4\n",
            "0x",
            "0xffffffff",
            "0xffffffffffffffff",
            "0x100",
            "0x101",
            "0x102",
            "0x108",
            "0x11",
            "0x12",
            "0x200000008",
            "set 0x50 0 4\n",
            "set 0x50 1 4\n",
            "set 0x70 0 4\n",
            "set 0x30 1 4\n",
        ],
    },
    Target {
        name: "computer",
        check: |input| {
            computer_input(input);
        },
        corpus: &[
            "",
            "\x01",
            "\x02\x10\0\x20\0",
            "\x03\u{ff}\x04\x1f\x03\x02\x02",
            "\x04\0\0\0\0\u{ff}\x04\x1f\x03",
            "\x05\x01\0\x01\0\u{fe}\u{ff}\x03\0",
            "\x06ctrl+shift+Return",
            "\x07Hello, you!\n",
        ],
        words: &[
            "\0", "\u{ff}", "\x01", "\x02", "\x03", "\x05", "\x20\x03", "\x1f\x03", "+", "ctrl",
            "alt", "shift", "super", "Return", "A", "exclam", "plus", "F12", "\n", "\t", "é",
        ],
    },
    Target {
        name: "compositor",
        check: |input| {
            compositor_input(input);
        },
        corpus: &[
            "",
            "\x17",
            "\x18\x07\0\0\0",
            "\x01\0\0\0\x13",
            concat!(
                "\x19\0\0\0\x19\x01\0\0\0\u{ff}\u{ff}\u{ff}\u{ff}\x02\0\0\0",
                "\u{80}\x02\0\0\u{c8}\0\0\0\x01t\0a",
                "\x19\0\0\0\x19\x02\0\0\0\0\0\0\0\0\0\0\0",
                "\x01\0\0\0\x01\0\0\0\0\"\0\\",
                "\x01\0\0\0\x13",
            ),
            "\x05\0\0\0\x12\u{89}PNG\x03\0\0\0\x12\r\n\x01\0\0\0\x13",
            "\x0f\0\0\0\x14no window here",
            "\x1a\x01\0\0\0",
            "\x1b\x01\0\0\0\x05\0\x06\0\x07\0\x08\0",
            "\x1c\u{ff}\u{ff}\u{ff}\u{ff}",
            "\x1d\x07\0\0\0",
            "\x01\0\0\0\x16",
            "\x05\0\0\0\x1e\x03\0\0\0\x01\0\0\0\x13",
            "\x1f\x01\0\0\0",
            "\x20\x01\0\0\0/a/1\0press",
            "\x03\0\0\0\x21{}\x01\0\0\0\x13",
            "\x22",
        ],
        words: &[
            "\0\0\0",
            "\x01\0\0\0\x13",
            "\x12",
            "\x13",
            "\x14",
            "\x16",
            "\x17",
            "\x18",
            "\x1a",
            "\x1b",
            "\x1f",
            "\x20",
            "\x21",
            "\x22",
            "\x1c",
            "\x1d",
            "\x1e",
            "\x19",
            "\u{ff}\u{ff}\u{ff}\u{ff}",
            "\x01",
            "\x02",
            "\u{89}PNG",
            "é",
            "\"",
        ],
    },
    Target {
        name: "mcp-server",
        check: |input| {
            server_input(input);
        },
        corpus: &[
            "",
            concat!(
                "POST /mcp HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: 40\r\n\r\n",
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            ),
            concat!(
                "POST /mcp HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: 90\r\n\r\n",
                r#"{"jsonrpc":"2.0","id":"i","method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
                "POST /mcp HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: 54\r\n\r\n",
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                "POST /mcp HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: 46\r\n\r\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            ),
            concat!(
                "POST /mcp HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: 125\r\n\r\n",
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"click","arguments":{"x":1,"y":2,"button":"right","count":2}}}"#,
                "POST /mcp HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: 77\r\n\r\n",
                r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"screenshot"}}"#,
                "POST /mcp HTTP/1.1\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: 105\r\n\r\n",
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"type","arguments":{"text":"é\"\n🦀"}}}"#,
            ),
            "GET /mcp HTTP/1.1\r\nOrigin: null\r\n\r\n",
            concat!(
                "POST /mcp HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: 119\r\n\r\n",
                r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"launch","arguments":{"command":["/bin/app","a b; c"]}}}"#,
                "POST /mcp HTTP/1.1\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: 129\r\n\r\n",
                r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"move","arguments":{"window":1,"x":5,"y":6,"width":7,"height":8}}}"#,
            ),
            concat!(
                "POST /mcp HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: 202\r\n\r\n",
                r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"batch","arguments":{"steps":[{"name":"click","arguments":{"x":1,"y":2}},{"name":"type","arguments":{"text":"h"}},{"name":"screenshot"}]}}}"#,
            ),
        ],
        words: &[
            "POST",
            " /mcp",
            " HTTP/1.1\r\n",
            "\r\n",
            "Content-Length: ",
            "Content-Type: application/json\r\n",
            "Transfer-Encoding: chunked\r\n",
            "Connection: close\r\n",
            "Origin: ",
            "\"jsonrpc\":\"2.0\"",
            "\"id\":",
            "\"method\":",
            "\"params\":",
            "\"tools/call\"",
            "\"name\":",
            "\"arguments\":",
            "\"result\":",
            "\"x\":",
            "\"to_y\":",
            "\"dy\":",
            "\"count\":",
            "\"button\":\"middle\"",
            "\"keys\":\"ctrl+l\"",
            "\"drag\"",
            "\"scroll\"",
            "\"key\"",
            "\"launch\"",
            "\"command\":[\"a\"]",
            "\"move\"",
            "\"width\":",
            "\"window\":",
            "\"batch\"",
            "\"steps\":[",
            "{\"name\":\"click\",\"arguments\":{\"x\":1,\"y\":2}},",
            "{\"name\":\"batch\"}",
            "1280",
            "-1",
            "65536",
            "1.5",
            "null",
            "[]",
        ],
    },
    Target {
        name: "png",
        check: |input| {
            png_input(input);
        },
        corpus: &["", "\0\0abc", "\x02\x01abcdefghijklmnopqr", "\u{ff}\u{ff}"],
        words: &["\0", "\u{ff}", "\x01", "\x10", "abc", "\u{80}\u{80}\u{80}"],
    },
    Target {
        name: "damage",
        check: |input| {
            damage_input(input);
        },
        corpus: &[
            "",
            // The whole screen, read whole.
            "\x10\0\0\0\0\0\0\0\0\0\x05\0\0\x20\x03\0\0",
            // Two changes, read 3 bytes at a time, the second at the
            // screen's bottom right corner.
            concat!(
                "\x03\x0a\0\0\0\x14\0\0\0\x1e\0\0\0\x28\0\0\0",
                "\u{f6}\x04\0\0\x16\x03\0\0\x0a\0\0\0\x0a\0\0\0",
            ),
            // A change just past the screen's right edge.
            "\x10\0\x05\0\0\0\0\0\0\x01\0\0\0\x01\0\0\0",
        ],
        words: &[
            "\0\0\0\0",
            "\0\x05\0\0",
            "\x20\x03\0\0",
            "\u{ff}\u{ff}\u{ff}\u{ff}",
            "\x01\0\0\0",
            "\x10",
            "\x01",
        ],
    },
    Target {
        name: "blit",
        check: |input| {
            blit_input(input);
        },
        corpus: &[
            "",
            // An opaque buffer of 4 by 4, at (2, 3), with the clip the whole
            // canvas.
            concat!("4 4 16 1 2 3 0 0 40 30\n", four!(four!("abcd")),),
            // A premultiplied buffer of 2 by 3, with a stride of 3 pixels,
            // half off the canvas's top left corner, clipped to its middle.
            concat!(
                "2 3 12 0 -1 -1 0 0 20 15\n",
                four!("\x10\x20\x30\x7f\0\0\0\0\x01\x02\x03\x04"),
            ),
            // A buffer of one row just above the canvas, and one of a single
            // column just left of it, where tiny-skia draws them inside it.
            "2 1 8 0 1 -1 0 0 40 30\n\x10\x20\x30\x7f\x10\x20\x30\x7f",
            "1 2 4 0 -1 1 0 0 40 30\n\x10\x20\x30\x7f\x10\x20\x30\x7f",
        ],
        words: &[
            " 0",
            " 1",
            " -1",
            " 4",
            " 16",
            " 40",
            " 30",
            " 2147483647",
            " -2147483648",
            "\n",
            "\0",
            "\x7f",
            "\u{ff}",
        ],
    },
    Target {
        name: "acp",
        check: |input| {
            acp_input(input);
        },
        corpus: &[
            "",
            include_str!("../../acp/tests/messages/initialize.request.json"),
            include_str!("../../acp/tests/messages/initialize.response.json"),
            include_str!("../../acp/tests/messages/session-new.request.json"),
            include_str!("../../acp/tests/messages/session-new.config_options.json"),
            include_str!("../../acp/tests/messages/session-prompt.request.json"),
            include_str!("../../acp/tests/messages/session-prompt.error.json"),
            include_str!("../../acp/tests/messages/session-update.plan.json"),
            include_str!("../../acp/tests/messages/session-update.tool_call.json"),
            include_str!("../../acp/tests/messages/session-update.available_commands.json"),
            include_str!("../../acp/tests/messages/session-request_permission.request.json"),
            include_str!("../../acp/tests/messages/session-request_permission.response.json"),
            include_str!("../../acp/tests/messages/_ap-runs.response.json"),
        ],
        words: &[
            "{",
            "}",
            "[",
            "]",
            ",",
            ":",
            "\"",
            "null",
            "-1",
            "65536",
            "2147483648",
            "1.5",
            "\"jsonrpc\":\"2.0\",",
            "\"id\":",
            "\"method\":",
            "\"params\":",
            "\"result\":",
            "\"error\":",
            "\"_meta\":",
            "\"sessionId\":",
            "\"type\":",
            "\"text\":",
            "\"blob\":",
            "\"sessionUpdate\":",
            "\"toolCallId\":",
            "\"title\":",
            "\"content\":",
            "\"outcome\":",
            "\"session/update\"",
            "\"session/new\"",
            "\"_ap/agents\"",
            "\"tool_call\"",
            "\"resource\"",
            "\"selected\"",
        ],
    },
    Target {
        name: "control",
        check: |input| {
            control_input(input);
        },
        corpus: &[
            "",
            concat!(
                r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/home/me","mcpServers":[],"_meta":{"ap/agent":"coder"}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":"run1","prompt":[{"type":"text","text":"hi"},{"type":"resource_link","uri":"file:///srv/work/a%20b/caf%C3%A9.md","name":"a"},{"type":"resource_link","uri":"file:///srv/work/","name":"b"},{"type":"resource_link","uri":"file:///srv/work/%2e%2e/c","name":"c"},{"type":"resource_link","uri":"https://example.com/d","name":"d"}]}}"#,
                "\n>",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"x","update":{"sessionUpdate":"tool_call","toolCallId":"c","title":"t","locations":[{"path":"/home/agent/work/a.rs"},{"path":"/home/agent/work/a/"},{"path":"/etc/passwd"}],"content":[{"type":"diff","path":"/home/agent/work/../b","newText":"b"}]}}}"#,
                "\n>",
                r#"{"jsonrpc":"2.0","id":"q","method":"session/request_permission","params":{"sessionId":"x","toolCall":{"toolCallId":"c","locations":[{"path":"/home/agent/work"}]},"options":[{"optionId":"y","name":"Yes","kind":"allow_once"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"result":{"outcome":{"outcome":"selected","optionId":"y"}}}"#,
                "\n>",
                r#"{"jsonrpc":"2.0","id":"t","method":"fs/read_text_file","params":{"sessionId":"x","path":"/etc/passwd"}}"#,
                "\n>",
                r#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":3,"method":"session/list","params":{}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":4,"method":"session/close","params":{"sessionId":"run1"}}"#,
            ),
            concat!(
                "@",
                r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/w","mcpServers":[{"name":"m","command":"x","args":[],"env":[]}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/w","mcpServers":[],"_meta":{"ap/agent":"other"}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":3,"method":"session/new","params":{"cwd":"/w","mcpServers":[],"_meta":{"ap/agent":"coder"}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"run2","prompt":[]}}"#,
                "\n>",
                r#"{"jsonrpc":"2.0","id":7,"method":"session/request_permission","params":{"sessionId":"x","toolCall":{"toolCallId":"c"},"options":[]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"run2"}}"#,
                "\n!the harness exited\n",
                r#"{"jsonrpc":"2.0","id":5,"method":"session/prompt","params":{"sessionId":"run1","prompt":[]}}"#,
            ),
            concat!(
                ">{}\n!\n",
                r#"{"jsonrpc":"2.0","id":1,"method":"_ap/agents"}"#,
                "\n{\n",
                r#"{"jsonrpc":"2.0","id":"a","method":"session/load","params":{}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":9}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/w","mcpServers":[],"_meta":{"ap/agent":"missing"}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"_ap/runs"}"#,
            ),
        ],
        words: &[
            "\n",
            "\n>",
            "\n!",
            "@",
            "{",
            "}",
            "[",
            "]",
            ",",
            "\"",
            "null",
            "1",
            "2",
            "\"jsonrpc\":\"2.0\",",
            "\"id\":1,",
            "\"id\":2,",
            "\"method\":",
            "\"params\":",
            "\"result\":",
            "\"error\":{\"code\":1,\"message\":\"m\"}",
            "\"sessionId\":\"run1\"",
            "\"sessionId\":\"run2\"",
            "\"session/new\"",
            "\"session/prompt\"",
            "\"session/cancel\"",
            "\"session/close\"",
            "\"session/list\"",
            "\"session/update\"",
            "\"session/request_permission\"",
            "\"initialize\"",
            "\"_ap/agents\"",
            "\"_ap/runs\"",
            "\"fs/write_text_file\"",
            "\"terminal/create\"",
            "\"_meta\":{\"ap/agent\":\"coder\"}",
            "\"stopReason\":\"end_turn\"",
            "\"outcome\":{\"outcome\":\"cancelled\"}",
            "\"locations\":[{\"path\":\"/home/agent/work/x\"}]",
            "{\"type\":\"resource_link\",\"uri\":\"file:///srv/work/x\",\"name\":\"x\"}",
            "file:///srv/work",
            "%2e%2e",
            "%2F",
            "/home/agent/work",
            "/../",
            "//",
            "/./",
        ],
    },
    Target {
        name: "file-link",
        check: |input| {
            same_file_path(input, control::file_path(input).as_deref());
        },
        corpus: &[
            "",
            "file:///home/me/my%20project/a.rs",
            "file://localhost/home/me/caf%C3%A9.md",
            "FILE:/home/me/a.rs#L2?x",
            "file:///a%2F..%2Fb?q=%zz",
            "file:///a%+1",
            "file:///a%FF",
            "file://server/a",
            "file:a",
            "file:///home/me/a b/é.md",
            "file:///app/[id].tsx",
            "file:///a#b#c",
        ],
        words: &[
            "file:",
            "FILE:",
            "//",
            "localhost",
            "LocalHost",
            "server",
            "/",
            "%",
            "%2",
            "%20",
            "%2F",
            "%2e",
            "%25",
            "%23",
            "%3F",
            "%C3%A9",
            "%FF",
            "%00",
            "%+1",
            "?",
            "#",
            "@",
            ":80",
            "[",
            "]",
            " ",
            "é",
        ],
    },
    Target {
        name: "marketplace",
        check: |input| {
            marketplace_input(input);
        },
        corpus: &[
            "",
            include_str!("../../extensions/tests/marketplace/claude-code-my-marketplace.json"),
            include_str!("../../extensions/tests/marketplace/codex-local-repo.json"),
        ],
        words: &[
            "{",
            "}",
            "[",
            "]",
            ",",
            ":",
            "\"",
            "\\\\",
            "\\u0000",
            "null",
            "\"name\"",
            "\"metadata\"",
            "\"pluginRoot\"",
            "\"plugins\"",
            "\"source\"",
            "\"local\"",
            "\"path\"",
            "\"github\"",
            "\"commands\"",
            "\"\"",
            "\".\"",
            "\"..\"",
            "\"./\"",
            "\"./plugins\"",
            "./",
            "../",
            "..",
            "/",
        ],
    },
    Target {
        name: "screens",
        check: |input| {
            screens_input(input);
        },
        corpus: &[
            "",
            // The whole screen.
            "\0\0\0\0\0\0\0\0\0\x05\0\0\x20\x03\0\0",
            // Two changes, the second at the screen's bottom right corner.
            concat!(
                "\x0a\0\0\0\x14\0\0\0\x1e\0\0\0\x28\0\0\0",
                "\u{f6}\x04\0\0\x16\x03\0\0\x0a\0\0\0\x0a\0\0\0",
            ),
            // A change, then one just past the screen's right edge.
            concat!(
                "\x0a\0\0\0\x14\0\0\0\x1e\0\0\0\x28\0\0\0",
                "\0\x05\0\0\0\0\0\0\x01\0\0\0\x01\0\0\0",
            ),
        ],
        words: &[
            "\0\0\0\0",
            "\0\x05\0\0",
            "\x20\x03\0\0",
            "\u{ff}\u{ff}\u{ff}\u{ff}",
            "\x01\0\0\0",
        ],
    },
    Target {
        name: "acp-frames",
        check: |input| {
            acp_frames_input(input);
        },
        corpus: &[
            "",
            // An ACP message, which either side sends, and a session of a
            // harness `h` in `/w`, which only the host sends.
            concat!(
                "\x03\0\0\0#{}",
                "\x30\0\0\0$\x01\0\0\0\0\0\0\0\0\0",
                "\x01\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
                "h\0/w\0\0\0\0\0",
            ),
            // That session again, with a driver that takes an error named
            // `CatalogNotReady` to mean signed out.
            concat!(
                "\x3f\0\0\0$\x01\0\0\0CatalogNotReady\0\0\0\0\0\0",
                "\x01\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
                "h\0/w\0\0\0\0\0",
            ),
            // Frames one byte too long: for an ACP message, and for any
            // other.
            "\x02\0\x40\0#",
            "\x01\0\x01\0\x01",
            // The longest ACP message's header, which ends too soon.
            "\x01\0\x40\0#{}",
        ],
        words: &[
            "#",
            "$",
            "\0",
            "\x01",
            "\x02",
            "\0\0\0",
            "\x01\0\0\0",
            "\x01\0\x01\0",
            "\0\0\x01\0",
            "\x01\0\x40\0",
            "\0\0\x40\0",
            "{}",
            "h\0",
            "/w\0",
        ],
    },
    Target {
        name: "pass-through",
        check: |input| {
            pass_through_input(input);
        },
        corpus: &[
            "",
            // A prompt that waits for the session, a turn with an update, a
            // question and its answer, a request for a file, a cancel, and
            // the prompt's answer.
            concat!(
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s","configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"claude-opus-5-5","options":[{"value":"claude-opus-5-5","name":"Opus"}]}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":"q","method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"c"},"options":[{"optionId":"y","name":"Yes","kind":"allow_once"}]}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":"q","result":{"outcome":{"outcome":"selected","optionId":"y"}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":"t","method":"fs/read_text_file","params":{"sessionId":"s","path":"/etc/passwd"}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"run"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":7,"result":{"stopReason":"cancelled"}}"#,
            ),
            // A prompt, and the end of the host's input, both before the
            // session opens, so the prompt reaches the harness before its
            // input ends.
            concat!(
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n>!\n",
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s","configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"claude-opus-5-5","options":[{"value":"claude-opus-5-5","name":"Opus"}]}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":7,"result":{"stopReason":"end_turn"}}"#,
            ),
            // A harness of another ACP version, whose session never opens.
            concat!(
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":2}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}}}"#,
            ),
            // Configured auth method, mode, model/effort options, and read-mode
            // auto-rejection so permission requests never reach the host.
            concat!(
                "@auth=api-key mode=auto cat:model=alias id:effort=high reject\n",
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"authMethods":[{"id":"api-key","name":"API key"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"},{"id":"auto","name":"Auto"}]},"configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"base","options":[{"value":"base","name":"Base"},{"value":"alias","name":"Alias"}]},{"id":"effort","name":"Effort","category":"thought_level","type":"select","currentValue":"medium","options":[{"value":"medium","name":"Medium"},{"value":"high","name":"High"}]}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":3,"result":{}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":4,"result":{"configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"resolved","options":[{"value":"resolved","name":"Resolved"}]},{"id":"effort","name":"Effort","category":"thought_level","type":"select","currentValue":"medium","options":[{"value":"medium","name":"Medium"},{"value":"high","name":"High"}]}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":5,"result":{"configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"resolved","options":[{"value":"resolved","name":"Resolved"}]},{"id":"effort","name":"Effort","category":"thought_level","type":"select","currentValue":"high","options":[{"value":"medium","name":"Medium"},{"value":"high","name":"High"}]}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":"q","method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"c"},"options":[{"optionId":"y","name":"Yes","kind":"allow_once"},{"optionId":"n","name":"No","kind":"reject_once"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":7,"result":{"stopReason":"end_turn"}}"#,
            ),
            // An authentication-required refusal reports AUTH_REQUIRED to the
            // host's prompt and ends the session.
            concat!(
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"Authentication required"}}"#,
            ),
            // The same for a refusal with the name that the configuration says
            // means signed out, whatever its code.
            concat!(
                "@signed-out=CatalogNotReady\n",
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"no","data":{"errorName":"CatalogNotReady"}}}"#,
            ),
            // A prompt that waits for the session and then for the harness's
            // servers, while the harness's update reaches the host.
            concat!(
                "@servers\n",
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"plan","description":"Plan","input":{"hint":"what"}}]}}}"#,
                "\n~\n",
                r#"{"jsonrpc":"2.0","id":7,"result":{"stopReason":"end_turn"}}"#,
            ),
            // A call of an MCP server's tool whose input nests too deep, from
            // its start to its end, with OpenCode's question and Antigravity's,
            // then a request for a file, and the prompt's answer.
            concat!(
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s"}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call","toolCallId":"c","title":"find","status":"in_progress","rawInput":{"a":^}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":0,"method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"c","rawInput":{"a":^}},"options":[{"optionId":"n","kind":"reject_once","name":"No"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"c","args":{"a":^},"rawInput":{"a":^}},"options":[]},"id":"1"}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"c","status":"failed","rawInput":{"a":^}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":"t","method":"fs/read_text_file","params":{"path":^}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":7,"result":{"stopReason":"end_turn","_meta":^}}"#,
            ),
            // The end of a call that nests too deep, whose ID is longer than an
            // outline holds.
            concat!(
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^","status":"failed","rawInput":^}}}"#,
            ),
            // The answer to `session/new`, which nests too deep.
            concat!(
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s","_meta":^}}"#,
            ),
            // Half of a surrogate pair in a call's input, in OpenCode's
            // question about it, and in its result. Then a question, a call's
            // end, and the prompt's answer whose names are the same without
            // such halves, and between them a line that isn't JSON.
            concat!(
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s"}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"c","status":"in_progress","rawInput":{"a":"\ud83d"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":0,"method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"c","rawInput":{"a":"\ud83d"}},"options":[{"optionId":"y","kind":"allow_once","name":"Yes"}]}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":0,"result":{"outcome":{"outcome":"selected","optionId":"y"}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"c","status":"completed","content":[{"type":"content","content":{"type":"text","text":"\ude00\ud83d\ud83d\ude00"}}]}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"d","rawInput":{"a\ud83d":1,"a\ud83e":2}},"options":[]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"d","rawInput":\ud83d},"options":[]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"d","status":"failed","rawInput":{"a\ud83d":1,"a\ud83e":2}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":7,"result":{"stopReason":"end_turn","_meta":{"a\ud83d":1,"a\ud83e":2}}}"#,
            ),
        ],
        words: &[
            "\\ud83d",
            "\\ude00",
            "^",
            "\n",
            "@auth=api-key mode=auto cat:model=alias reject\n",
            "@servers\n",
            "@signed-out=CatalogNotReady\n",
            "~",
            ">",
            ">!",
            "{",
            "}",
            ",",
            "\"",
            "null",
            "\"id\":0,",
            "\"id\":1,",
            "\"id\":2,",
            "\"id\":3,",
            "\"id\":4,",
            "\"id\":5,",
            "\"id\":7,",
            "\"id\":\"q\",",
            "\"result\":",
            "\"error\":{\"code\":-32603,\"message\":\"no\"}",
            "\"error\":{\"code\":-32603,\"message\":\"no\",\"data\":{\"errorName\":\"CatalogNotReady\"}}",
            "\"error\":{\"code\":-32000,\"message\":\"Authentication required\"}",
            "{\"protocolVersion\":1}",
            "{\"protocolVersion\":1,\"authMethods\":[{\"id\":\"api-key\",\"name\":\"API key\"}]}",
            "{\"sessionId\":\"s\"}",
            "\"modes\":{\"currentModeId\":\"default\",\"availableModes\":[{\"id\":\"auto\",\"name\":\"Auto\"}]}",
            "\"configOptions\":[{\"id\":\"m\",\"name\":\"M\",\"category\":\"model\",\"type\":\"select\",\"currentValue\":\"v\",\"options\":[]}]",
            "\"method\":\"session/request_permission\",",
            "\"method\":\"session/update\",",
            "\"method\":\"session/prompt\",",
            "\"method\":\"session/cancel\",",
            "\"method\":\"session/new\",",
            "\"method\":\"fs/write_text_file\",",
            "\"method\":\"terminal/create\",",
            "{\"stopReason\":\"end_turn\"}",
        ],
    },
    Target {
        name: "claude-driver",
        check: |input| {
            claude_input(input);
        },
        corpus: &[
            "",
            // A turn with thinking, text, a tool call and its result, a
            // question and its answer, and the turn's end, then a cancel
            // that comes too late, and the end of the host's input.
            concat!(
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hm"},{"type":"text","text":"hi"}]},"parent_tool_use_id":null}"#,
                "\n",
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Edit","input":{"file_path":"/w/a","old_string":"a","new_string":"b"}}]},"parent_tool_use_id":null}"#,
                "\n",
                r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Edit","input":{"file_path":"/w/a"},"permission_suggestions":[{"type":"setMode","mode":"acceptEdits","destination":"session"}],"tool_use_id":"t1"}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":1,"result":{"outcome":{"outcome":"selected","optionId":"allow_always"}}}"#,
                "\n",
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]},"tool_use_result":{"filePath":"/w/a"}}"#,
                "\n",
                r#"{"type":"result","subtype":"success","is_error":false,"result":"done","stop_reason":"end_turn"}"#,
                "\n",
                r#">{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"run"}}"#,
                "\n>!",
            ),
            // Three prompts, so two wait, a cancel that interrupts the turn
            // and ends those that wait, and the interrupted turn's end.
            concat!(
                r#">{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"a"}]}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"resource_link","uri":"/w/a","name":"a"}]}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"run","prompt":[]}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"run"}}"#,
                "\n",
                r#"{"type":"control_response","response":{"subtype":"success","request_id":"ap-1"}}"#,
                "\n",
                r#"{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["Request was aborted."]}"#,
            ),
            // A plan, a question that wants more than a yes or a no, an MCP
            // server's form, another request, and a turn that fails.
            concat!(
                r#">{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"a"}]}}"#,
                "\n>!\n",
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"TaskCreate","input":{"subject":"s"}}]}}"#,
                "\n",
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]},"tool_use_result":{"task":{"id":"1","subject":"s"}}}"#,
                "\n",
                r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{},"tool_use_id":"t2"}}"#,
                "\n",
                r#"{"type":"control_request","request_id":"r2","request":{"subtype":"elicitation","mcp_server_name":"m","message":"?"}}"#,
                "\n",
                r#"{"type":"control_request","request_id":3,"request":{"subtype":"hook_callback"}}"#,
                "\n",
                r#"{"type":"result","subtype":"success","is_error":true,"result":"API Error"}"#,
            ),
            // A turn that Claude Code says it started, and a turn of its own,
            // whose `result` leaves the prompt behind it waiting until a
            // cancel makes Claude Code drop it.
            concat!(
                r#">{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"a"}]}}"#,
                "\n",
                r#"{"type":"command_lifecycle","command_uuid":"00000000-0000-4000-8000-000000000001","state":"started"}"#,
                "\n",
                r#"{"type":"result","subtype":"success","stop_reason":"end_turn"}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"b"}]}}"#,
                "\n",
                r#"{"type":"result","subtype":"success","stop_reason":"end_turn","origin":{"kind":"task-notification"}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"run"}}"#,
                "\n",
                r#"{"type":"control_response","response":{"subtype":"success","request_id":"00000000-0000-4000-8000-000000000002","response":{"cancelled":true}}}"#,
                "\n>!",
            ),
            // A turn of Claude Code's own that a cancel stops with no prompt
            // open, between two cancels while no turn runs.
            concat!(
                r#">{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"run"}}"#,
                "\n",
                r#"{"type":"system","subtype":"init"}"#,
                "\n",
                r#">{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"run"}}"#,
                "\n",
                r#"{"type":"result","subtype":"error_during_execution","is_error":true,"origin":{"kind":"task-notification"}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"run"}}"#,
            ),
            // Its commands, a turn whose start names one more that only works in a
            // terminal, and a list that changed.
            concat!(
                r#"{"type":"control_response","response":{"subtype":"success","request_id":"ap-commands","response":{"commands":[{"name":"a","description":"A","argumentHint":"[b]"},{"name":"color","description":"C"},{"name":"d","description":"D"}]}}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"/a b"}]}}"#,
                "\n",
                r#"{"type":"system","subtype":"init","terminal_slash_commands":["color","d"]}"#,
                "\n",
                r#"{"type":"system","subtype":"commands_changed","commands":[{"name":"e","description":"E"}]}"#,
                "\n",
                r#"{"type":"result","subtype":"success","stop_reason":"end_turn"}"#,
            ),
            // A question that nests too deep, whose no makes the turn's end so
            // too, a form, and a request that nothing knows, before a prompt
            // that waits.
            concat!(
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":8,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"mcp__n__find","input":{"a":^}}]},"parent_tool_use_id":null}"#,
                "\n",
                r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"mcp__n__find","input":{"a":^},"tool_use_id":"t1"}}"#,
                "\n",
                r#"{"request":{"requested_schema":^,"subtype":"elicitation"},"request_id":"r2","type":"control_request"}"#,
                "\n",
                r#"{"type":"control_request","request_id":"r3","request":{"subtype":"mcp_message","message":^}}"#,
                "\n",
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","is_error":true}]},"tool_use_result":^}"#,
                "\n",
                r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","total_cost_usd":0.1,"permission_denials":[{"tool_input":{"a":^}}]}"#,
                "\n",
                r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn"}"#,
            ),
            // Half of a surrogate pair in a question, its answer, and the
            // call's result. Then a question whose names are the same without
            // such halves, a line that isn't JSON, and the turn's end, which
            // repeats the question's input.
            concat!(
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"mcp__n__find","input":{"a":"\ud83d"}}]},"parent_tool_use_id":null}"#,
                "\n",
                r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"mcp__n__find","input":{"a":"\ud83d"},"tool_use_id":"t1"}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":1,"result":{"outcome":{"outcome":"selected","optionId":"allow_once"}}}"#,
                "\n",
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"\ude00\ud83d\ud83d\ude00"}]}}"#,
                "\n",
                r#"{"type":"control_request","request_id":"r2","request":{"subtype":"can_use_tool","tool_name":"mcp__n__find","input":{"a\ud83d":1,"a\ud83e":2},"tool_use_id":"t2"}}"#,
                "\n",
                r#"{"type":"control_request","request_id":"r3","request":{"subtype":"can_use_tool"},"x":\ud83d}"#,
                "\n",
                r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","permission_denials":[{"tool_input":{"a\ud83d":1,"a\ud83e":2}}]}"#,
            ),
        ],
        words: &[
            "\\ud83d",
            "\\ude00",
            "^",
            "\"type\":\"system\",",
            "\"subtype\":\"init\",",
            "\"subtype\":\"commands_changed\",",
            "\"commands\":[{\"name\":\"a\",\"description\":\"A\"}]",
            "\"terminal_slash_commands\":[\"a\"]",
            "\"request_id\":\"ap-commands\",",
            "\n",
            ">",
            ">!",
            "{",
            "}",
            ",",
            "\"",
            "null",
            "true",
            "\"type\":\"assistant\",",
            "\"type\":\"user\",",
            "\"type\":\"result\",",
            "\"type\":\"control_request\",",
            "\"type\":\"control_cancel_request\",",
            "\"type\":\"control_response\",",
            "\"response\":{\"request_id\":\"00000000-0000-4000-8000-000000000001\",\"response\":{\"cancelled\":true}}",
            "\"type\":\"command_lifecycle\",",
            "\"command_uuid\":\"00000000-0000-4000-8000-000000000001\",",
            "\"state\":\"started\",",
            "\"state\":\"cancelled\",",
            "\"type\":\"tool_use\",",
            "\"type\":\"tool_result\",",
            "\"type\":\"text\",",
            "\"type\":\"thinking\",",
            "\"message\":{\"content\":[",
            "\"parent_tool_use_id\":\"t1\",",
            "\"tool_use_id\":\"t1\",",
            "\"id\":\"t1\",",
            "\"is_error\":true,",
            "\"request_id\":\"r1\",",
            "\"request\":{\"subtype\":\"can_use_tool\",",
            "\"subtype\":\"interrupt\"",
            "\"subtype\":\"elicitation\"",
            "\"requires_user_interaction\":true,",
            "\"suppress_always_allow_rule\":true,",
            "\"permission_suggestions\":[{}],",
            "\"stop_reason\":\"max_tokens\",",
            "\"stop_reason\":\"refusal\",",
            "\"name\":\"Write\",",
            "\"name\":\"NotebookEdit\",",
            "\"name\":\"TodoWrite\",",
            "\"name\":\"TaskUpdate\",",
            "\"input\":{\"todos\":[{\"content\":\"c\",\"status\":\"pending\"}]}",
            "\"input\":{\"taskId\":\"1\",\"status\":\"deleted\"}",
            "\"tool_use_result\":{\"originalFile\":\"o\"}",
            "\"id\":1,",
            "\"id\":7,",
            "\"result\":{\"outcome\":{\"outcome\":\"selected\",\"optionId\":\"allow_once\"}}",
            "\"result\":{\"outcome\":{\"outcome\":\"cancelled\"}}",
            "\"method\":\"session/prompt\",",
            "\"method\":\"session/cancel\",",
        ],
    },
    Target {
        name: "codex-driver",
        check: |input| {
            codex_input(input);
        },
        corpus: &[
            "",
            // The thread starts, and a turn has a summary of its reasoning,
            // text, a command that writes and asks, the host's answer, a
            // plan, and its end, and then the host's input ends.
            concat!(
                r#"{"id":0,"result":{}}"#,
                "\n",
                r#"{"id":1,"result":{"thread":{"id":"t"}}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"id":2,"result":{"turn":{"id":"u"}}}"#,
                "\n",
                r#"{"method":"item/reasoning/summaryTextDelta","params":{"threadId":"t","turnId":"u","itemId":"r","delta":"hm","summaryIndex":0}}"#,
                "\n",
                r#"{"method":"item/agentMessage/delta","params":{"threadId":"t","turnId":"u","itemId":"m","delta":"hi"}}"#,
                "\n",
                r#"{"method":"item/started","params":{"threadId":"t","turnId":"u","item":{"type":"commandExecution","id":"c","command":"ls","cwd":"/w","status":"inProgress","commandActions":[{"type":"listFiles","command":"ls"}]}}}"#,
                "\n",
                r#"{"method":"item/commandExecution/outputDelta","params":{"threadId":"t","turnId":"u","itemId":"c","delta":"a\n"}}"#,
                "\n",
                r#"{"method":"item/commandExecution/requestApproval","id":0,"params":{"threadId":"t","turnId":"u","itemId":"c","availableDecisions":["accept","acceptForSession","cancel"]}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":3,"result":{"outcome":{"outcome":"selected","optionId":"allow_always"}}}"#,
                "\n",
                r#"{"method":"item/completed","params":{"threadId":"t","turnId":"u","item":{"type":"commandExecution","id":"c","command":"ls","cwd":"/w","status":"completed","aggregatedOutput":"a\n"}}}"#,
                "\n",
                r#"{"method":"turn/plan/updated","params":{"threadId":"t","turnId":"u","plan":[{"step":"s","status":"inProgress"}]}}"#,
                "\n",
                r#"{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"u","status":"completed"}}}"#,
                "\n>!",
            ),
            // Three prompts, so two wait, a cancel before Codex names the
            // turn, which ends those that wait, and the interrupted turn's
            // end, after the host's input has ended.
            concat!(
                r#">{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"a"}]}}"#,
                "\n",
                r#"{"id":0,"result":{}}"#,
                "\n",
                r#"{"id":1,"result":{"thread":{"id":"t"}}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"resource_link","uri":"/w/a","name":"a"}]}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"run","prompt":[]}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"run"}}"#,
                "\n>!\n",
                r#"{"id":2,"result":{"turn":{"id":"u"}}}"#,
                "\n",
                r#"{"id":3,"result":{}}"#,
                "\n",
                r#"{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"u","status":"interrupted"}}}"#,
            ),
            // Questions that want more than a yes or a no, another request,
            // a question about more permissions that the host refuses, and
            // a turn that fails.
            concat!(
                r#"{"id":0,"result":{}}"#,
                "\n",
                r#"{"id":1,"result":{"thread":{"id":"t"}}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"a"}]}}"#,
                "\n>!\n",
                r#"{"method":"item/tool/requestUserInput","id":"q","params":{"threadId":"t","turnId":"u","itemId":"i","questions":[]}}"#,
                "\n",
                r#"{"method":"mcpServer/elicitation/request","id":1,"params":{"threadId":"t","serverName":"m","mode":"url"}}"#,
                "\n",
                r#"{"method":"item/tool/call","id":2,"params":{"threadId":"t","turnId":"u","tool":"x"}}"#,
                "\n",
                r#"{"method":"item/permissions/requestApproval","id":3,"params":{"threadId":"t","turnId":"u","itemId":"p","permissions":{"network":{"enabled":true}}}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":3,"result":{"outcome":{"outcome":"selected","optionId":"reject_once"}}}"#,
                "\n",
                r#"{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"u","status":"failed","error":{"message":"no"}}}}"#,
            ),
            // A thread that can't start.
            concat!(
                r#"{"id":0,"result":{}}"#,
                "\n",
                r#"{"id":1,"error":{"code":-32600,"message":"no"}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"run","prompt":[]}}"#,
            ),
            // Its skills, for which a prompt that names one waits, and skills that
            // changed, which it can't list.
            concat!(
                r#"{"id":0,"result":{}}"#,
                "\n",
                r#"{"id":1,"result":{"thread":{"id":"t"}}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"/a b"}]}}"#,
                "\n",
                r#"{"id":-1,"result":{"data":[{"cwd":"/work","skills":[{"name":"a","description":"A","path":"/a","enabled":true}]}]}}"#,
                "\n",
                r#"{"id":2,"result":{"turn":{"id":"u"}}}"#,
                "\n",
                r#"{"method":"skills/changed","params":{}}"#,
                "\n",
                r#"{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"u","status":"completed"}}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"/a"}]}}"#,
                "\n",
                r#"{"id":-2,"error":{"message":"no"}}"#,
                "\n",
                r#"{"id":3,"result":{"turn":{"id":"v"}}}"#,
                "\n",
                r#"{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"v","status":"completed"}}}"#,
            ),
            // An answer to `initialize` whose ID is zero in another form.
            concat!(
                r#"{"id":-0,"result":{}}"#,
                "\n",
                r#"{"id":1,"result":{"thread":{"id":"t"}}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"run","prompt":[]}}"#,
                "\n",
                r#"{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"u","status":"completed"}}}"#,
            ),
            // An MCP server's tool whose input nests too deep, from its start
            // to its end, then each other question and a request that nothing
            // knows, and the turn's end.
            concat!(
                r#"{"id":0,"result":{}}"#,
                "\n",
                r#"{"id":1,"result":{"thread":{"id":"t"}}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"method":"item/started","params":{"threadId":"t","item":{"type":"mcpToolCall","id":"c1","server":"n","tool":"find","status":"inProgress","arguments":{"a":^}}}}"#,
                "\n",
                r#"{"method":"mcpServer/elicitation/request","id":0,"params":{"threadId":"t","_meta":{"tool_params":{"a":^}}}}"#,
                "\n",
                r#"{"method":"item/completed","params":{"threadId":"t","item":{"type":"mcpToolCall","id":"c1","server":"n","tool":"find","status":"failed","arguments":{"a":^}}}}"#,
                "\n",
                r#"{"method":"item/commandExecution/requestApproval","id":1,"params":{"threadId":"t","itemId":"c1","commandActions":^}}"#,
                "\n",
                r#"{"params":{"reason":^},"id":"two","method":"item/fileChange/requestApproval"}"#,
                "\n",
                r#"{"method":"item/permissions/requestApproval","id":3,"params":{"permissions":^}}"#,
                "\n",
                r#"{"method":"item/tool/requestUserInput","id":4,"params":{"questions":^}}"#,
                "\n",
                r#"{"method":"item/tool/call","id":5,"params":{"arguments":^}}"#,
                "\n",
                r#"{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"u","status":"completed"}}}"#,
            ),
        ],
        words: &[
            "^",
            "\"id\":-1,",
            "\"id\":-2,",
            "\"method\":\"skills/changed\",",
            "\"data\":[{\"skills\":[{\"name\":\"a\",\"path\":\"/a\",\"enabled\":true}]}]",
            "\"text\":\"/a\"",
            "\n",
            ">",
            ">!",
            "{",
            "}",
            ",",
            "\"",
            "null",
            "\"id\":0,",
            "\"id\":1,",
            "\"id\":2,",
            "\"id\":3,",
            "\"result\":{}",
            "\"error\":{\"message\":\"no\"}",
            "\"threadId\":\"t\",",
            "\"turnId\":\"u\",",
            "\"itemId\":\"c\",",
            "\"thread\":{\"id\":\"t\"}",
            "\"turn\":{\"id\":\"u\"}",
            "\"method\":\"turn/started\",",
            "\"method\":\"turn/completed\",",
            "\"method\":\"item/started\",",
            "\"method\":\"item/completed\",",
            "\"method\":\"item/agentMessage/delta\",",
            "\"method\":\"item/reasoning/summaryPartAdded\",",
            "\"method\":\"item/commandExecution/outputDelta\",",
            "\"method\":\"item/fileChange/outputDelta\",",
            "\"method\":\"item/mcpToolCall/progress\",",
            "\"method\":\"item/commandExecution/requestApproval\",",
            "\"method\":\"item/fileChange/requestApproval\",",
            "\"method\":\"item/permissions/requestApproval\",",
            "\"method\":\"serverRequest/resolved\",",
            "\"type\":\"agentMessage\",",
            "\"type\":\"reasoning\",",
            "\"type\":\"fileChange\",",
            "\"type\":\"mcpToolCall\",",
            "\"type\":\"webSearch\",",
            "\"type\":\"update\",\"move_path\":\"/w/b\"",
            "\"changes\":[{\"path\":\"/w/a\",\"kind\":{\"type\":\"add\"},\"diff\":\"@@\\n-a\\n+b\\n\"}]",
            "\"status\":\"interrupted\"",
            "\"status\":\"failed\"",
            "\"availableDecisions\":[{\"acceptWithExecpolicyAmendment\":{}}]",
            "\"result\":{\"outcome\":{\"outcome\":\"selected\",\"optionId\":\"allow_once\"}}",
            "\"method\":\"session/prompt\",",
            "\"method\":\"session/cancel\",",
        ],
    },
    Target {
        name: "session-files",
        check: |input| {
            session_files_input(input);
        },
        corpus: &[
            "",
            // Claude Code's file: a prompt, reasoning, text, a command and a
            // file and their results, a plan, the turn's end, and the cost.
            concat!(
                r#"{"type":"user","message":{"role":"user","content":"Run it."},"isSidechain":false}"#,
                "\n",
                r#"{"type":"assistant","message":{"model":"opus","content":[{"type":"thinking","thinking":"hm"}],"stop_reason":"tool_use","usage":{"input_tokens":10,"cache_creation_input_tokens":5,"cache_read_input_tokens":7,"output_tokens":4,"output_tokens_details":{"thinking_tokens":3}}},"requestRef":"r1"}"#,
                "\n",
                r#"{"type":"assistant","message":{"model":"opus","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}],"stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":4}},"requestRef":"r1"}"#,
                "\n",
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"a","is_error":false}]},"toolUseResult":{"stdout":"a"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"model":"opus","content":[{"type":"tool_use","id":"t2","name":"Write","input":{"file_path":"/w/a","content":"b"}}],"stop_reason":"tool_use"},"requestId":"r2"}"#,
                "\n",
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t2","content":"ok"}]},"toolUseResult":{"originalFile":"a"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t3","name":"TaskCreate","input":{"subject":"s"}}]},"requestedModel":"opus"}"#,
                "\n",
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t3","content":"ok"}]},"toolUseResult":{"task":{"id":"1","subject":"s"}}}"#,
                "\n",
                r#"{"type":"assistant","message":{"model":"opus","content":[{"type":"text","text":"done"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}},"requestRef":"r3"}"#,
                "\n",
                r#"{"type":"system","subtype":"turn_duration","durationMs":12}"#,
                "\n",
                r#"{"type":"cost-state","totalCostUSD":0.5}"#,
            ),
            // Claude Code's file: a turn that is interrupted, one that
            // fails, and one that stops at its limit, then what no turn
            // holds, and what nobody knows.
            concat!(
                r#"{"type":"user","message":{"content":[{"type":"text","text":"a"},{"type":"image","source":{}}]}}"#,
                "\n",
                r#"{"type":"user","message":{"content":[{"type":"text","text":"[Request interrupted by user]"}]}}"#,
                "\n",
                r#"{"type":"user","message":{"content":"b"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"model":"<synthetic>","content":[{"type":"text","text":"API Error"}]},"isApiErrorMessage":true,"error":"authentication_failed"}"#,
                "\n",
                r#"{"type":"attachment","attachment":{"type":"queued_command","commandMode":"prompt","prompt":"c"}}"#,
                "\n",
                r#"{"type":"attachment","attachment":{"type":"max_turns_reached"}}"#,
                "\n",
                r#"{"type":"user","message":{"content":"<bash-stdout>a</bash-stdout>"}}"#,
                "\n",
                r#"{"type":"user","message":{"content":"d"},"isSidechain":true}"#,
                "\n",
                r#"{"type":"summary","summary":"s"}"#,
                "\n",
                r#"{"type":"unknown"}"#,
            ),
            // Codex's file: a prompt, reasoning, text, a tool call of each
            // kind, the tokens, and the turn's end.
            concat!(
                r#"{"type":"session_meta","payload":{"id":"s","thread_source":"user"}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"u"}}"#,
                "\n",
                r#"{"type":"turn_context","payload":{"turn_id":"u","model":"gpt"}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","id":"i","content":[{"type":"text","text":"Go."}]}}}"#,
                "\n",
                r#"{"type":"token_usage_record","payload":{"turn_id":"u","usage":{"input_tokens":10,"cached_input_tokens":3,"cache_write_input_tokens":2,"output_tokens":5,"reasoning_output_tokens":1,"total_tokens":15}}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"Reasoning","id":"r","summary_text":["One.","Two."]}}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"c","command":["bash","-lc","ls a"],"cwd":"file:///w%20a","parsed_cmd":[{"type":"list_files","cmd":"ls a"}],"status":"completed","aggregated_output":"a\n","exit_code":0}}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"FileChange","id":"f","changes":{"/w/a":{"type":"update","unified_diff":"@@ -1 +1 @@\n-a\n+b\n","move_path":"/w/b"},"/w/c":{"type":"add","content":"c\n"}},"status":"failed","stderr":"no"}}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"McpToolCall","id":"m","server":"s","tool":"t","arguments":{"a":1},"status":"completed","result":{"content":[{"type":"text","text":"b"}]}}}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"DynamicToolCall","id":"d","tool":"t","arguments":{},"status":"completed","content_items":[{"type":"inputText","text":"b"}],"success":true}}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"SubAgentActivity","id":"a","kind":"started"}}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"WebSearch","id":"w","query":"q"}}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"ImageView","id":"v","path":"file:///w/a.png"}}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"AgentMessage","id":"g","content":[{"type":"Text","text":"done"}]}}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"task_complete","turn_id":"u"}}"#,
            ),
            // Codex's file: a turn that is interrupted, and one that fails,
            // then what no turn holds, and what nobody knows.
            concat!(
                r#"{"type":"session_meta","payload":{}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"text","text":"a"},{"type":"image","image_url":"b"}]}}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"Plan","text":"1. Look."}}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"turn_aborted","reason":"interrupted"}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"text","text":"c"}]}}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"task_complete","error":{"message":"no","codex_error_info":"usage_limit_exceeded"}}}"#,
                "\n",
                r#"{"type":"response_item","payload":{"type":"message"}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"ContextCompaction"}}}"#,
                "\n",
                r#"{"type":"unknown","payload":{}}"#,
            ),
            // The file of a subagent of Codex's, which has no turn of the
            // user's.
            concat!(
                r#"{"type":"session_meta","payload":{"thread_source":"subagent"}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"text","text":"a"}]}}}"#,
            ),
        ],
        words: &[
            "\n",
            "{",
            "}",
            "[",
            "]",
            ",",
            "\"",
            "null",
            "true",
            "-1",
            "1e999",
            "18446744073709551615",
            "\\u001b",
            "\\ud800",
            "\u{202e}",
            "\"type\":\"user\",",
            "\"type\":\"assistant\",",
            "\"type\":\"attachment\",",
            "\"type\":\"text\",",
            "\"type\":\"tool_use\",",
            "\"type\":\"tool_result\",",
            "\"message\":{\"content\":[",
            "\"content\":",
            "\"id\":\"t1\",",
            "\"tool_use_id\":\"t1\",",
            "\"is_error\":true,",
            "\"isMeta\":true,",
            "\"interruptedByShutdown\":true,",
            "\"toolEndsTurn\":true,",
            "\"name\":\"Edit\",",
            "\"name\":\"NotebookEdit\",",
            "\"name\":\"WebSearch\",",
            "\"name\":\"TaskUpdate\",",
            "\"input\":{\"taskId\":\"1\",\"status\":\"deleted\"}",
            "\"stop_reason\":\"max_tokens\",",
            "\"stop_reason\":\"refusal\",",
            "\"usage\":{\"input_tokens\":18446744073709551615,\"output_tokens\":1},",
            "\"totalCostUSD\":",
            "\"type\":\"event_msg\",",
            "\"type\":\"token_usage_record\",",
            "\"payload\":",
            "\"type\":\"item_completed\",",
            "\"type\":\"task_complete\",",
            "\"item\":{\"type\":\"UserMessage\",",
            "\"item\":{\"type\":\"CommandExecution\",",
            "\"type\":\"Extension\",\"kind\":\"web.search\",",
            "\"type\":\"CollabAgentToolCall\",\"tool\":\"send_message\",",
            "\"kind\":\"interrupted\",",
            "\"status\":\"declined\",",
            "\"error\":{\"message\":\"no\"},",
            "\"cwd\":\"file:///%\",",
            "%c3%a9",
        ],
    },
    Target {
        name: "replay",
        check: |input| {
            replay_input(input);
        },
        corpus: &[
            "",
            // A fresh run that signs in, and says its model: a prompt in two
            // parts, reasoning, a tool call and its result, a plan, text, the
            // session's title, and a turn with no answer.
            concat!(
                "auth model\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"authMethods":[{"id":"key","name":"Key"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"result":{}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":3,"result":{"sessions":[{"sessionId":"c","cwd":"/w","_meta":{"opencode/child-session":true}},{"sessionId":"s","cwd":"/w","updatedAt":"2026-12-22T12:00:00Z"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"available_commands_update","availableCommands":[]}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"Look "}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"here."}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"hm"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call","toolCallId":"t","title":"ls","kind":"execute","status":"in_progress","locations":[{"path":"/w/a"}],"rawInput":{"command":"ls"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"t","status":"completed","content":[{"type":"diff","path":"/w/a","oldText":"a","newText":"b"}]}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"plan","entries":[{"content":"c","priority":"high","status":"pending"}]}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"session_info_update","title":"t","updatedAt":null,"_meta":{}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"More."}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":4,"result":{"configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"opus","options":[{"value":"opus","name":"Opus"}]}]}}"#,
                "\n",
            ),
            // A fresh run with neither, whose sessions come on two pages, and
            // whose first turn ends when the second session's starts.
            concat!(
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"result":{"sessions":[{"sessionId":"s","cwd":"/w","updatedAt":"2026-12-22T12:00:00.5+01:00"}],"nextCursor":"n"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":3,"result":{"sessions":[{"sessionId":"o","cwd":"/o","updatedAt":"2026-12-22T12:00:00Z"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"a"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":4,"result":{}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"o","update":{"sessionUpdate":"user_message_chunk","content":{"type":"resource_link","uri":"file:///w/a","name":"a"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"o","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"b"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"o","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"image","data":"","mimeType":"image/png"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":5,"result":{}}"#,
                "\n",
            ),
            // A resumed run, which adds one turn to the one it had, and signs
            // in only once the harness asks.
            concat!(
                "resume auth\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"Authentication required"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":3,"result":{}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":4,"result":{"sessions":[{"sessionId":"s","cwd":"/w","updatedAt":"2026-12-22T11:00:00Z"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"old"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":5,"result":{}}"#,
                "\n---\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"result":{"sessions":[{"sessionId":"s","cwd":"/w","updatedAt":"2026-12-22T12:00:00Z"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"old"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"new"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":3,"result":{}}"#,
                "\n",
            ),
            // A run that resumes a session that the harness doesn't list, and
            // that ends before the turn it adds has an answer.
            concat!(
                "resume target\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"result":{"sessions":[]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"old"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":3,"result":{}}"#,
                "\n---\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"result":{"sessions":[]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"old"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"new"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":3,"result":{}}"#,
                "\n",
            ),
            // A harness that can't say which sessions it had before the run.
            concat!(
                "resume target\n",
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"no"}}"#,
                "\n---\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
                "\n",
            ),
            // Two prompts in a row with an ID each, as OpenCode's have, so the
            // first is a turn with no answer.
            concat!(
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"result":{"sessions":[{"sessionId":"s","cwd":"/w","updatedAt":"2026-12-22T12:00:00Z"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","messageId":"m","content":{"type":"text","text":"a"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","messageId":"n","content":{"type":"text","text":"b"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"c"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":3,"result":{}}"#,
                "\n",
            ),
            // One prompt in two chunks, which have the same ID.
            concat!(
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"result":{"sessions":[{"sessionId":"s","cwd":"/w","updatedAt":"2026-12-22T12:00:00Z"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","messageId":"m","content":{"type":"text","text":"a"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","messageId":"m","content":{"type":"text","text":"b"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"c"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":3,"result":{}}"#,
                "\n",
            ),
        ],
        words: &[
            "\n",
            "\n---\n",
            "auth ",
            "model ",
            "resume ",
            "target ",
            "{",
            "}",
            "[",
            "]",
            ",",
            "\"",
            "null",
            "-1",
            "\\u001b",
            "\\ud800",
            "\u{202e}",
            "\"id\":1,",
            "\"id\":2,",
            "\"id\":3,",
            "\"id\":4,",
            "\"id\":5,",
            "\"result\":{},",
            "\"error\":{\"code\":-32000,\"message\":\"\"},",
            "\"method\":\"session/update\",",
            "\"method\":\"session/request_permission\",",
            "\"sessionId\":\"s\",",
            "\"sessionId\":\"o\",",
            "\"messageId\":\"m\",",
            "\"_meta\":{\"a\":1},",
            "\"nextCursor\":\"n\",",
            "\"updatedAt\":\"2026-12-22T12:00:00Z\",",
            "\"sessionUpdate\":\"user_message_chunk\",",
            "\"sessionUpdate\":\"agent_message_chunk\",",
            "\"sessionUpdate\":\"tool_call\",\"toolCallId\":\"t\",",
            "\"sessionUpdate\":\"usage_update\",\"used\":1,\"size\":2,",
            "\"sessionUpdate\":\"session_info_update\",",
            "\"sessionUpdate\":\"current_mode_update\",",
            "\"sessionUpdate\":\"available_commands_update\",\"availableCommands\":[],",
            "\"content\":{\"type\":\"text\",\"text\":\"a\"},",
            "\"status\":\"pending\",",
            "\"title\":null,",
            "\"terminal\":true,",
        ],
    },
    Target {
        name: "run-transcript",
        check: |input| {
            run_transcript_input(input);
        },
        corpus: &[
            "",
            // A turn with a link, reasoning, text that would drive a
            // terminal, a tool call on files inside the share and outside
            // it, its result, a plan, the cost, and an answer with tokens,
            // then a cancel, which comes too late.
            concat!(
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"x","prompt":[{"type":"text","text":"hi"},{"type":"resource_link","uri":"file:///w/a","name":"a"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"x","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"hm"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"x","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"\u001b[2J"#,
                "\u{202e}\u{9b}",
                r#""}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"x","update":{"sessionUpdate":"tool_call","toolCallId":"t","title":"Edit","kind":"edit","status":"pending","locations":[{"path":"/home/agent/work/a"},{"path":"/etc/passwd"}]}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"x","update":{"sessionUpdate":"tool_call_update","toolCallId":"t","status":"completed","content":[{"type":"diff","path":"/home/agent/work/a","oldText":"a","newText":"b"},{"type":"diff","path":"/home/agent/work/../b","newText":"b"}]}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"x","update":{"sessionUpdate":"plan","entries":[{"content":"c","priority":"high","status":"pending"}]}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"x","update":{"sessionUpdate":"usage_update","used":1,"size":2,"cost":{"amount":0.5,"currency":"USD"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":7,"result":{"stopReason":"end_turn","_meta":{"ap/usage":{"inputTokens":7,"outputTokens":2,"totalTokens":9},"ap/model":"opus"}}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"x"}}"#,
            ),
            // What a transcript leaves out: an answer to no turn, a question
            // and its answer, what the user said again, and what is no
            // message. Then a turn that is cancelled, one that fails, one
            // that isn't signed in, and a stop.
            concat!(
                r#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"method":"session/request_permission","params":{"sessionId":"x","toolCall":{"toolCallId":"t"},"options":[{"optionId":"a","name":"A","kind":"allow_once"}]}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":1,"result":{"outcome":{"outcome":"cancelled"}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"x","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"hi"}}}}"#,
                "\n{\n",
                r#">{"jsonrpc":"2.0","id":"a","method":"session/prompt","params":{"sessionId":"x","prompt":[]}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"x"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":"a","result":{"stopReason":"end_turn"}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":"x","prompt":[]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"no"}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"x","prompt":[]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32000,"message":"no"}}"#,
                "\n>!",
            ),
            // More than the transcript holds, and what comes after it.
            concat!(
                r#">{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"x","prompt":[{"type":"text","text":"a"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"x","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":""#,
                four!(four!(four!(four!(four!("long"))))),
                r#""}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"x","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"b"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}"#,
            ),
        ],
        words: &[
            "\n",
            ">",
            ">!",
            "{",
            "}",
            "[",
            "]",
            ",",
            "\"",
            "null",
            "-1",
            "1e999",
            "\\u001b",
            "\\u0000",
            "\\u202e",
            "\\ud800",
            "\u{202e}",
            "\u{2066}",
            "\u{7f}",
            "\u{9b}",
            "\u{2028}",
            "\"id\":1,",
            "\"id\":7,",
            "\"id\":null,",
            "\"result\":{\"stopReason\":\"cancelled\"},",
            "\"error\":{\"code\":-32000,\"message\":\"no\",\"data\":{}},",
            "\"_meta\":{\"ap/time\":\"2026-12-22T12:00:00Z\"},",
            "\"_meta\":{\"ap/model\":\"\\u001b\"},",
            "\"_meta\":{\"ap/usage\":{\"inputTokens\":18446744073709551615}},",
            "\"method\":\"session/prompt\",",
            "\"method\":\"session/cancel\",",
            "\"sessionId\":\"y\",",
            "\"sessionUpdate\":\"agent_message_chunk\",",
            "\"sessionUpdate\":\"tool_call\",\"title\":\"a\",",
            "\"content\":{\"type\":\"text\",\"text\":\"a\"},",
            "\"rawInput\":{\"a\":\"\\u0085\"},",
            "\"locations\":[{\"path\":\"/home/agent/work/b\"}],",
            "/home/agent/work",
            "/../",
        ],
    },
    Target {
        name: "call",
        check: |input| {
            call_input(input);
        },
        corpus: &[
            "",
            "\x01",
            "\x02reviewer\0Review the diff.",
            "\x03ab12cd34\0",
            "\x04ab12cd34",
            "\x05ab12cd34",
            "\x02\0Review the diff.",
            "\x03ab12cd34\0\u{ff}",
        ],
        words: &[
            "\0",
            "\x01",
            "\x02",
            "\x03",
            "\x04",
            "\x05",
            "reviewer",
            "ab12cd34",
            "\u{c3}\u{a9}",
            "\u{ff}",
        ],
    },
    Target {
        name: "lock",
        check: |input| {
            lock_input(input);
        },
        corpus: &[
            "",
            concat!(
                "HARNESS claude 2.1.311 0000000000000000000000000000000000000000000000000000000000000000\n",
                "OS minimal 13-ap.2 1111111111111111111111111111111111111111111111111111111111111111\n",
                "SOURCE https://github.com/torvalds/linux v6.12 refs/tags/v6.12 0123456789abcdef0123456789abcdef01234567\n",
                "MODEL opus claude-opus-5-5\n",
            ),
            concat!(
                "HARNESS codex 0.171.0 2222222222222222222222222222222222222222222222222222222222222222 - -\n",
                "MODEL - gpt-5.5\n",
            ),
            concat!(
                "HARNESS codex 0.171.0 arm64 2222222222222222222222222222222222222222222222222222222222222222 - x86_64 -\n",
                "OS minimal 13-ap.2 x86_64 1111111111111111111111111111111111111111111111111111111111111111 arm64 1111111111111111111111111111111111111111111111111111111111111111\n",
            ),
            "MODEL \"my model\" \"weird\\\"name\\\\\\\\x\"\n",
            "MODEL opus claude-opus-5-5\nMODEL sonnet claude-sonnet-5-5\n",
            "MODEL opus \"bad model\"\n",
        ],
        words: &[
            "\n",
            " ",
            "HARNESS ",
            "OS ",
            "SOURCE ",
            "MODEL ",
            "model ",
            "x86_64 ",
            "arm64 ",
            "claude",
            "codex",
            "minimal",
            "standard",
            "desktop",
            "compositor",
            "opus",
            "claude-opus-5-5",
            "gpt-5.5",
            "-",
            "credentials",
            "2.1.311",
            "13-ap.2",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "0123456789abcdef0123456789abcdef01234567",
            "refs/heads/main",
            "\"\"",
            "\\\"",
            "\\\\",
            "\\u{a}",
            "\\u{7f}",
        ],
    },
    Target {
        name: "model-report",
        check: |input| {
            model_report_input(input);
        },
        corpus: &[
            "",
            "claude-opus-5-5",
            "gpt-5.5",
            "anthropic/claude-haiku-5-5",
            "bad model",
            "bad\nmodel",
            "\x1b[21t\u{202e}opus",
            "mmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmm",
        ],
        words: &[
            "claude-opus-5-5",
            "gpt-5.5",
            "/",
            "-",
            ".",
            " ",
            "\n",
            "\r",
            "\t",
            "\0",
            "\x1b[21t",
            "\u{202e}",
            "é",
            "🦀",
            "mmmmmmmmmmmmmmmm",
        ],
    },
    Target {
        name: "targz",
        check: |input| {
            targz_input(input);
        },
        corpus: &[
            "",
            "\x1f\u{8b}\x08\0\0\0\0\0\0\u{ff}",
            "antigravity",
            "12 path=antigravity\n",
            "ustar\0",
            "ustar ",
        ],
        words: &[
            "\x1f\u{8b}\x08",
            "ustar\0",
            "ustar ",
            "antigravity",
            "path=",
            "size=",
            "\0",
            "\n",
            "./",
        ],
    },
    Target {
        name: "av1",
        check: |input| {
            av1_input(input);
        },
        corpus: &[
            // Empty input (defaults).
            "",
            // Small non-8-aligned lossy XRGB sequence with partial dirty masks and keyframe refresh.
            "\x00\x05\x07\x30\x03\x02\x01\x00\x55\u{aa}\x01\u{80}\u{ff}",
            // Lossless I420 single-superblock sequence (q=0, palette + WHT).
            "\x05\x1f\x1f\x00\x02\x00\x03\x10\x20\x30\x40\x50\x60",
            // Multi-superblock XRGB sequence with clean-SB skip and cluster-spanning VFR gap.
            "\x00\x40\x40\x28\x03\x04\x00\x00\u{ff}\u{ff}\x02\x01\x00",
            // Multi-word dirty mask (514x450 -> 72 superblocks = 2 u64 words).
            "\x0e\x00\x00\x40\x02\x00\x01\x00\x01\x00\x00\x00\x00\x00\x00\x00\x01",
            // High-q noisy edge case with non-multiple-of-64 dimensions (130x90).
            "\x00\x40\x2c\u{ff}\x03\x06\u{ff}\u{aa}\x03\x02\x01\u{fe}\x12\x34",
            // Low-contrast I420 texture, which is coded in 16x16 transforms with coefficients.
            "\x01\x1f\x1f\x10\x03\x02\x0c\x14\x05\x1b\x09\x12\x00\x17\x0e\x1d\x07",
        ],
        words: &[
            "\0",
            "\x01",
            "\x04",
            "\x0e",
            "\x1f",
            "\x30",
            "\x40",
            "\u{80}",
            "\u{ff}",
            "\x00\x00\x00\x00",
            "\u{ff}\u{ff}\u{ff}\u{ff}",
        ],
    },
    Target {
        name: "reftable",
        check: |input| {
            reftable_input(input);
        },
        // Each character is a byte, so an id of 20 letters is one. A record
        // is how much of the last name it shares, the length of the rest
        // and a type, the rest, an update, and a value.
        corpus: &[
            "",
            "\0#HEAD\0\x0crefs/heads/m",
            "\0arefs/heads/m\0AAAAAAAAAAAAAAAAAAAA\x0b\nn\0BBBBBBBBBBBBBBBBBBBBCCCCCCCCCCCCCCCCCCCC",
            "\0arefs/heads/m\0AAAAAAAAAAAAAAAAAAAA\u{100}\0arefs/heads/n\0BBBBBBBBBBBBBBBBBBBB",
            "\0arefs/heads/m\0AAAAAAAAAAAAAAAAAAAA\u{101}\0`refs/heads/m\0",
            "\0arefs/heads/m\0AAAAAAAAAAAAAAAAAAAA\x0b\x0bs\0\x0crefs/heads/m",
        ],
        words: &[
            "\0arefs/heads/m\0AAAAAAAAAAAAAAAAAAAA",
            "\0crefs/heads/s\0\x0crefs/heads/m",
            "\x0b\tz\0BBBBBBBBBBBBBBBBBBBB",
            "\x0b\x08z\0",
            "\x0b\x0bz\0\x0crefs/heads/m",
            "\u{100}",
            "\u{101}",
            "\x01",
            "\x0b",
            "\x0c",
            "\x0d",
            "\t",
            "\u{80}",
            "\u{ff}",
            "/",
            "..",
            "~",
            "\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        ],
    },
    Target {
        name: "tokens",
        check: |input| {
            tokens_input(input);
        },
        corpus: &[
            "",
            "a",
            "abcd",
            "abcde",
            "# System\n\nNever push to main. Always run tests first.\n",
            "---\nname: pdf\ndescription: Extract text and fill forms in PDF files.\n---\nUse pdftotext.\n",
            r#"{"mcpServers":{"github":{"command":"npx","args":["-y","@modelcontextprotocol/server-github"]}}}"#,
            "pub fn tokens(text: &[u8]) -> usize { text.len().div_ceil(4) }\n",
            "请用简洁的中文总结这段代码的主要改动，并指出潜在的边界条件。",
            "🚀🔥✅❌🐛🎉🛠️📦🔒🌐",
            "                                                                ",
        ],
        words: &[
            "# ",
            "## ",
            "```rust\n",
            "```\n",
            "---\n",
            "name: ",
            "description: ",
            "{\"mcpServers\":{",
            "\"command\":\"",
            "}}",
            "Never ",
            "Always ",
            "    ",
            "                ",
            "é",
            "🦀",
            "中文",
            "日本語",
            "\r\n",
            "\0",
        ],
    },
    Target {
        name: "mcp-tools",
        check: |input| {
            mcp_tools_input(input);
        },
        corpus: &[
            "",
            "Read, Bash(git:*), mcp__github__create_issue",
            "mcp__plugin_tools_jot__note mcp__ap__list_agents mcp__ap__screenshot mcp__ap__bogus",
            "mcp__* mcp__ mcp__ap mcp__ap__* mcp__a__b__c",
            "mcp_github_create_issue mcp_my_tools_jot_note mcp_ap_list_agents mcp_ap_batch mcp__notes__add",
            "notes_note jot_note ap_list_agents ap_screenshot github_create_issue read_file opencode_list_mcp_resources",
            "mcp__github__create_issue(repo:*, branch:main) mcp__ap__*_agent",
        ],
        words: &[
            "mcp__",
            "mcp_",
            "plugin_",
            "ap",
            "notes",
            "list_agents",
            "screenshot",
            "batch",
            "__",
            "_",
            "*",
            "(",
            ")",
            ",",
            " ",
            "read_file",
            "\u{202e}",
            "\0",
        ],
    },
    Target {
        name: "lint-system",
        check: |input| {
            lint_system_input(input);
        },
        corpus: &[
            "",
            // Over SYSTEM_LINES (200 lines): 256 lines trigger `system-size`.
            four!(four!(four!(four!("Keep changes small.\n")))),
            // Explicit small byte limit triggers `system-unread`.
            "LIMIT 32\nAlways verify every output before replying to the user.\n",
            // Antigravity's 24,000-byte adapter limit triggers `system-unread`.
            "LIMIT antigravity\n\x02PAD24KAlways check the diff carefully.\n",
            // Duplicate 20-word paragraph wrapped across two SYSTEM values.
            concat!(
                "Intro line.\n\n",
                "alpha beta gamma delta epsilon\n",
                "zeta eta theta iota\tkappa\u{a0}lambda ",
                "mu nu xi omicron pi rho sigma tau upsilon\n",
                "\x1e",
                "alpha beta gamma delta epsilon zeta eta theta iota kappa ",
                "lambda mu nu xi omicron pi rho sigma tau upsilon\n",
            ),
            // Contradicting lines across fences, list markers, prefixes, and values.
            concat!(
                "- Use tabs.\n",
                "```markdown\n",
                "```not-a-close\n",
                "Never use tabs.\n",
                "```\n",
                "~~~\n",
                "Don't use tabs.\n",
                "~~~\n",
                "````\n",
                "```\n",
                "Do not use tabs.\n",
                "```\n",
                "````\n",
                "```inline``` is not a fence.\n",
                "NEVER USE TABS!\n",
                "* Always use spaces?\n",
                "1. do not   use\tspaces;\n",
                "2) Must keep logs:\n",
                "+ don't keep logs,\n",
                "Do write docs.\n",
                "Must not write docs...\r\n",
                "```\n",
                "Always ignore unclosed fence.\n",
                "\x1e",
                "Never ignore unclosed fence.\n",
            ),
            // Oversized SYSTEM value (> MAX_FILE) suppresses `system-unread` and other rules.
            "LIMIT 32\n\x02OVERAlways use tabs.\nNever use tabs.\n\x1eSmall follow-up.\n",
            // Control characters and bidi overrides inside SYSTEM text never leak into findings.
            "LIMIT 16\nAlways use \x1b[31mtabs\u{202e}.\nNever use \x1b[31mtabs\u{202e}.\n",
        ],
        words: &[
            "LIMIT none\n",
            "LIMIT 32\n",
            "LIMIT antigravity\n",
            "LIMIT claude\n",
            "LIMIT codex\n",
            "LIMIT opencode:2.4.4\n",
            "LIMIT opencode:2.4.3\n",
            "\x1e",
            "\x02OVER",
            "\x02PAD24K",
            "```\n",
            "````\n",
            "~~~\n",
            "Never ",
            "Do not ",
            "Don't ",
            "Must not ",
            "Always ",
            "Must ",
            "Do ",
            "- ",
            "* ",
            "+ ",
            "1. ",
            "2) ",
            "\n\n",
            "\r\n",
            "\u{a0}",
            "\x1b[31m",
            "\u{202e}",
            "\u{2066}",
            "\0",
        ],
    },
    Target {
        name: "lint-skill",
        check: |input| {
            lint_skill_input(input);
        },
        corpus: &[
            "",
            // Over SKILL_LINES (500 lines): 512 body lines trigger `skill-size`.
            concat!(
                "---\nname: report\ndescription: Summarize reports cleanly.\n---\n",
                four!(four!(four!(four!("Step line.\n")))),
                four!(four!(four!(four!("Step line.\n")))),
            ),
            // Oversized SKILL.md (> MAX_FILE) parsed by `extensions::skill` triggers `skill-size`.
            concat!(
                "\x02OVER",
                "---\nname: big\ndescription: Oversized skill.\n---\n",
                "Always use tabs.\nNever use tabs.\n",
            ),
            // Cross-SYSTEM and SKILL.md `duplicate-text` and `rule-conflict`.
            concat!(
                "SYSTEM\n",
                "Always use tabs.\n\n",
                "one two three four five six seven eight nine ten ",
                "eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty\n",
                "\x1e",
                "---\nname: style\ndescription: Format source code and enforce lint rules.\n---\n",
                "```rust\nNever use tabs.\n```\n",
                "Never use tabs.\n\n",
                "one two three four five six seven eight nine ten\n",
                "eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty\n",
            ),
            // Two valid SKILL.md files parsed by `extensions::skill` triggering `trigger-overlap`.
            concat!(
                "---\nname: pdf\ndescription: Read, extract, merge, split, and print PDF files.\n---\n",
                "Use pdftotext.\n",
                "\x1e",
                "---\nname: pdf-forms\ndescription: Read, extract, merge, split, and print PDF forms.\n---\n",
                "Fill forms.\n",
            ),
            // Block scalars, CRLF, BOM, unclosed front matter, and control/bidi bytes in body.
            concat!(
                "---\r\nname: blocks\r\ndescription: >\r\n  Handle \x1b[31mblock\u{202e} text.\r\n---\r\n",
                "Always check \x1b[31moutputs\u{202e}.\r\nNever check \x1b[31moutputs\u{202e}.\r\n",
                "\x1e",
                "\u{feff}---\nname: unclosed\ndescription: missing fence\nAlways run tests.\n",
            ),
        ],
        words: &[
            "\x1e",
            "SYSTEM\n",
            "\x02OVER",
            "---\n",
            "---\r\n",
            "name: ",
            "description: ",
            "description: |\n  ",
            "description: >\n  ",
            "allowed-tools: ",
            "pdf",
            "pdf-forms",
            "style",
            "report",
            "```\n",
            "~~~\n",
            "Always ",
            "Never ",
            "Do not ",
            "Must not ",
            "\n\n",
            "\u{feff}",
            "\x1b[31m",
            "\u{202e}",
            "\u{2066}",
            "\0",
        ],
    },
    Target {
        name: "lint-overlap",
        check: |input| {
            lint_overlap_input(input);
        },
        corpus: &[
            "",
            // Overlapping PDF descriptions (14 of 17 words >= 2/3).
            concat!(
                "pdf\tRead, extract, merge, split, rotate, watermark, sign, fill, inspect, ",
                "convert, validate, compress, print PDF files.\x1e",
                "pdf-forms\tRead, extract, merge, split, rotate, watermark, sign, fill, inspect, ",
                "convert, validate, compress, print PDF interactive forms.",
            ),
            // Extension-chosen names with control chars and bidi overrides must be escaped.
            "pdf\x1b[31m\n\tBuild and deploy web apps.\x1epdf\u{202e}forms\u{2066}\r\tBuild and deploy web apps quickly.",
            // Unicode letters, digits, punctuation, and YAML block scalars.
            "first\t>\n  Café-v2! café, v2.\n  Parse JSON2_data 2026.\x1esecond\t|\n  CAFÉ V2 parse json2 data 2026!",
            // Near miss (< 2/3), punctuation-only (0 words), and exact 2/3 boundary.
            concat!(
                "near-a\tone two three four five\x1e",
                "near-b\tone two three six seven\x1e",
                "punct\t--- !!! ...\x1e",
                "exact-a\tAlpha beta.\x1e",
                "exact-b\tAlpha beta gamma.",
            ),
            // Oversized SKILL.md alongside overlapping skills.
            concat!(
                "big\t\x02OVERInspect database schemas and migrate SQL tables.\x1e",
                "zeta\tInspect database schemas and migrate SQL tables.\x1e",
                "at\tInspect database schemas and migrate SQL tables.",
            ),
        ],
        words: &[
            "\x1e",
            "\t",
            "\x02OVER",
            "pdf",
            "forms",
            "Read, extract, merge, split ",
            "Build and deploy web apps ",
            "Café-v2 ",
            "JSON2_data 2026 ",
            ">\n  ",
            "|\n  ",
            "---\n",
            ": ",
            "\"",
            "\\",
            "\n",
            "\r",
            "\x1b[31m",
            "\u{061c}",
            "\u{200f}",
            "\u{202e}",
            "\u{2066}",
            "\0",
        ],
    },
    Target {
        name: "attach",
        check: |input| {
            attach_input(input);
        },
        corpus: &[
            "",
            // Text in colors, the modes that change what your keys send, and
            // a cursor moved away from the text, 3 bytes at a time.
            concat!(
                "24 80 3\n\x1b[2J\x1b[3;5Hbefore \x1b[1;31mred\x1b[m\r\n",
                "\x1b[?1h\x1b=\x1b[?2004h\x1b[?1002;1006h\x1b[4 q\x1b[?25l\x1b[12;40H",
            ),
            // The normal screen behind the alternate one.
            "10 40 7\n\x1b[3;5Hnormal\x1b7\x1b[?1049h\x1b[5;5H\x1b[44malternate\x1b[K",
            // Wide and combined characters at the edge of a line that wraps.
            "4 6 1\nabcde中文字e\u{301}🦀🦀🦀\r\n\u{2764}\u{fe0f}abcde\u{2764}\u{fe0f}",
            // Lines edited in a scroll region, then a smaller and a larger
            // terminal.
            concat!(
                "8 20 64\none\r\ntwo\r\nthree\r\nfour\x1b[2;4r\x1b[?6h\x1b[2;2H\x1b[L\x1b[2M",
                "\x1bM\x1b[3S\x1b[2T\x1b[4@\x1b[2P\x1b[3X\x1b[5b\0",
                "2 7 64\nsmaller\0",
                "12 30 64\nlarger\x1b[1;30H#\n\n",
            ),
            // What `vt100` drops: character sets, keyboard modes, a saved
            // cursor, and a title that ends between two attaches.
            concat!(
                "8 20 5\n\x1b(0lqk\x1b)A\x0e\x1b7\x1b[>1u\x1b[=3;2u\x1b[>4;2m\x1b[?1004h",
                "\x1b[?1047h\x1b[4;4Hleft\x1b[s\x1b[?47l\x1b[!p\x1b]0;half a \0",
                "8 20 5\ntitle\x07\x1b8\x1b[<u",
            ),
            // Tab stops, and characters where autowrap is off and insert mode
            // is on, then a narrower terminal.
            concat!(
                "4 12 9\n\x1b[5G\x1bH\x1b[9G\x1b[g\x1b[11G\x1bH\r\ta\x1b[2Ib\x1b[Zc\x1bDd\x1bE",
                "\x1b[?7l\x1b7long enough to end中\x1b[4b\x1b[?7h\x1b[4h\r中insert\x1b[3b\0",
                "4 8 9\n\t\x1b[3g\x1b[3G\x1bH\x1b[?1016h\x1b[?1007l\x1b[?2031h",
            ),
        ],
        words: &[
            "\0",
            "1 1 1\n",
            "2 2 1\n",
            "50 200 4096\n",
            "\n",
            "\r\n",
            "\x08",
            "\t",
            "\x1b[",
            "\x1b[H",
            "\x1b[999;999H",
            "\x1b[999C",
            "\x1b[2J",
            "\x1b[J",
            "\x1b[1J",
            "\x1b[K",
            "\x1b[1K",
            "\x1b[2K",
            "\x1b[L",
            "\x1b[M",
            "\x1b[P",
            "\x1b[@",
            "\x1b[X",
            "\x1b[9b",
            "\x1b[S",
            "\x1b[T",
            "\x1b[2;3r",
            "\x1b[r",
            "\x1b[?6h",
            "\x1b[?47h",
            "\x1b[?47l",
            "\x1b[?1047h",
            "\x1b[?1047l",
            "\x1b[?1048h",
            "\x1b[?1048l",
            "\x1b[?1049h",
            "\x1b[?1049l",
            "\x1b[?1000h",
            "\x1b[?1005h",
            "\x1b[?1016h",
            "\x1b[?1007l",
            "\x1b[?2031h",
            "\x1b[?7l",
            "\x1b[?7h",
            "\x1b[4h",
            "\x1b[4l",
            "\x1b[I",
            "\x1b[Z",
            "\x1b[g",
            "\x1b[3g",
            "\x1b[?25l",
            "\x1b[7m",
            "\x1b[48;5;200m",
            "\x1b[38;2;1;2;3m",
            "\x1b[2;3;4m",
            "\x1b[m",
            "\x1b7",
            "\x1b8",
            "\x1bM",
            "\x1bD",
            "\x1bE",
            "\x1bH",
            "\x1bc",
            "\x1b[s",
            "\x1b[u",
            "\x1b[!p",
            "\x1b(0",
            "\x1b)0",
            "\x0e",
            "\x0f",
            "\x1b[>1u",
            "\x1b[<u",
            "\x1b[=5;2u",
            "\x1b[>4;2m",
            "\x1b[?1004h",
            "\x1b]0;",
            "\x1b_G",
            "\x07",
            "\x1b\\",
            "\x18",
            "中",
            "\u{301}",
            "\u{fe0f}",
            "\u{2764}",
            "\u{200d}",
            "\u{9b}",
            "x",
            "        ",
        ],
    },
    // The driver of `pass-through` with lines too long to pass on, apart from
    // its other lines, because each takes as long as hundreds of those.
    Target {
        name: "pass-through-long",
        check: |input| {
            pass_through_input(input);
        },
        corpus: &[
            // A question, and the update after it.
            concat!(
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":"q","method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"c","title":"%"},"options":[]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}}}"#,
            ),
            // A request whose ID and method come last, and an update.
            r#"{"params":{"path":"/it","content":"%"},"method":"fs/write_text_file","id":2,"jsonrpc":"2.0"}"#,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"%"}}}}"#,
            // A request whose ID leaves an answer no room.
            r#"{"jsonrpc":"2.0","id":"%","method":"terminal/create"}"#,
            // In an open session, an edit's end as OpenCode writes it and a
            // failed one as Antigravity does, then an update with no status,
            // one whose ID is too long, and one with a name that is.
            concat!(
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s"}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"c","status":"completed","content":[{"type":"diff","path":"/w/a","oldText":"%","newText":"b"}],"rawOutput":{"status":"failed"}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"d","name":"edit_file","args":{"toolCallId":"e"},"status":"failed","rawInput":"%"}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"c","title":"%"}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"%","status":"completed"}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"c","status":"completed","%":1,"  ":2}}}"#,
            ),
            // The answer to a prompt, after one to a prompt that nobody sent.
            concat!(
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s"}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":8,"result":{"stopReason":"end_turn","_meta":"%"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":7,"result":{"stopReason":"end_turn","_meta":"%"}}"#,
            ),
            // The answer to `session/new`, and a refusal of `initialize`.
            concat!(
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s","_meta":"%"}}"#,
            ),
            r#"{"jsonrpc":"2.0","id":0,"error":{"code":-32603,"message":"%"}}"#,
        ],
        words: &[
            "\\ud83d",
            "\\ude00",
            "%",
            "{",
            "}",
            "[",
            "]",
            ",",
            ":",
            "\"",
            "\\\"",
            "\\u0069",
            "null",
            "\"id\":3,",
            "\"id\":\"q\",",
            "\"jsonrpc\":\"2.0\",",
            "\"method\":\"session/request_permission\",",
            "\"method\":\"terminal/create\",",
            "\"result\":{}",
            "\"sessionId\":\"s\",",
            "\"sessionUpdate\":\"tool_call_update\",",
            "\"toolCallId\":\"c\",",
            "\"status\":\"completed\",",
            "\"rawOutput\":\"%\",",
            "\"id\":0,",
            "\"id\":1,",
            "\"id\":7,",
            "\"result\":\"%\"",
        ],
    },
    // The driver of `claude` with lines too long for a message, as
    // `pass-through-long` is of `pass-through`.
    Target {
        name: "claude-driver-long",
        check: |input| {
            claude_input(input);
        },
        corpus: &[
            // An edit, a call that fails, and a plan, whose results are too
            // long, and the turn's end.
            concat!(
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Edit","input":{"file_path":"/w/a","old_string":"a","new_string":"b"}},{"type":"tool_use","id":"t2","name":"mcp__n__find","input":{}},{"type":"tool_use","id":"t3","name":"TodoWrite","input":{"todos":[{"content":"c","status":"pending"}]}}]},"parent_tool_use_id":null}"#,
                "\n",
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]},"tool_use_result":{"originalFile":"%"}}"#,
                "\n",
                r#"{"tool_use_result":{"id":["%",{"type":"no"}]},"message":{"content":[{"content":[{"type":"text","text":"x"}],"is_error":true,"tool_use_id":"t2","type":"tool_result"},{"type":"tool_result","tool_use_id":"t3"}]},"type":"user"}"#,
                "\n",
                r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn"}"#,
            ),
            // A question, whose no makes the turn's end too long as well, a
            // form, and a request that nothing knows, before a prompt that
            // waits.
            concat!(
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":8,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"%"},"tool_use_id":"t1"}}"#,
                "\n",
                r#"{"request":{"message":"%","subtype":"elicitation"},"request_id":"r2","type":"control_request"}"#,
                "\n",
                r#"{"type":"control_request","request_id":"r3","request":{"subtype":"mcp_message","message":{"id":"%"}}}"#,
                "\n",
                r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","total_cost_usd":0.1,"usage":{"input_tokens":1,"output_tokens":2},"permission_denials":[{"tool_input":{"command":"%"}}]}"#,
                "\n",
                r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn"}"#,
            ),
            // An ID that is too long, of a call and of a question, and text
            // that is.
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"%"}]}}"#,
            r#"{"type":"control_request","request_id":"%","request":{"subtype":"can_use_tool"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"%"}]}}"#,
        ],
        words: &[
            "\\ud83d",
            "\\ude00",
            "%",
            "{",
            "}",
            "[",
            "]",
            ",",
            ":",
            "\"",
            "\\\"",
            "\\u0074",
            "\n",
            "\"t1\"",
            "\"t3\"",
            "\"type\":\"user\",",
            "\"message\":",
            "\"content\":",
            "\"is_error\":true,",
            "{\"type\":\"tool_result\",\"tool_use_id\":\"t1\"}",
            "\"type\":\"result\",",
            "\"type\":\"control_request\",",
            "\"request_id\":\"r1\",",
            "\"request\":",
            "\"subtype\":\"can_use_tool\",",
        ],
    },
    // The driver of `codex` with lines too long for a message, likewise.
    Target {
        name: "codex-driver-long",
        check: |input| {
            codex_input(input);
        },
        corpus: &[
            // A command that ends, and a patch that starts, asks, and ends,
            // each in a line that is too long, and the turn's end.
            concat!(
                r#"{"id":0,"result":{}}"#,
                "\n",
                r#"{"id":1,"result":{"thread":{"id":"t"}}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"method":"item/started","params":{"threadId":"t","item":{"type":"commandExecution","id":"c1","command":"ls","status":"inProgress"}}}"#,
                "\n",
                r#"{"method":"item/completed","params":{"threadId":"t","item":{"type":"commandExecution","id":"c1","command":"ls","status":"completed","aggregatedOutput":"%"}}}"#,
                "\n",
                r#"{"method":"item/started","params":{"item":{"type":"fileChange","id":"c2","changes":[{"diff":"%","path":"/w/a","kind":{"type":"delete"}}],"status":"inProgress"},"threadId":"t"}}"#,
                "\n",
                r#"{"method":"item/fileChange/requestApproval","id":5,"params":{"threadId":"t","itemId":"c2"}}"#,
                "\n",
                r#"{"params":{"item":{"changes":[{"diff":"%"}],"status":"declined","id":"c2","type":"fileChange"},"threadId":"t"},"method":"item/completed"}"#,
                "\n",
                r#"{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"u","status":"completed"}}}"#,
            ),
            // A call that its turn left open, and that ends in the next.
            concat!(
                r#"{"id":0,"result":{}}"#,
                "\n",
                r#"{"id":1,"result":{"thread":{"id":"t"}}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":8,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"method":"item/started","params":{"threadId":"t","item":{"type":"commandExecution","id":"c1","command":"ls","status":"inProgress"}}}"#,
                "\n",
                r#"{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"u","status":"completed"}}}"#,
                "\n",
                r#"{"method":"item/completed","params":{"threadId":"t","item":{"type":"commandExecution","id":"c1","aggregatedOutput":"%"}}}"#,
                "\n",
                r#"{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"v","status":"completed"}}}"#,
            ),
            // The same, where the first turn fails to start.
            concat!(
                r#"{"id":0,"result":{}}"#,
                "\n",
                r#"{"id":1,"result":{"thread":{"id":"t"}}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":8,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"method":"item/started","params":{"threadId":"t","item":{"type":"commandExecution","id":"c1","command":"ls","status":"inProgress"}}}"#,
                "\n",
                r#"{"id":2,"error":{"message":"no"}}"#,
                "\n",
                r#"{"method":"item/completed","params":{"threadId":"t","item":{"type":"commandExecution","id":"c1","aggregatedOutput":"%"}}}"#,
                "\n",
                r#"{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"v","status":"completed"}}}"#,
            ),
            // Each question, and a request that nothing knows.
            concat!(
                r#"{"method":"item/commandExecution/requestApproval","id":1,"params":{"threadId":"t","itemId":"c1","reason":"%"}}"#,
                "\n",
                r#"{"params":{"reason":"%"},"id":"two","method":"item/fileChange/requestApproval"}"#,
                "\n",
                r#"{"method":"item/permissions/requestApproval","id":3,"params":{"reason":"%"}}"#,
                "\n",
                r#"{"method":"mcpServer/elicitation/request","id":4,"params":{"message":"%"}}"#,
                "\n",
                r#"{"method":"item/tool/requestUserInput","id":5,"params":{"questions":["%"]}}"#,
                "\n",
                r#"{"method":"item/tool/call","id":6,"params":{"arguments":"%"}}"#,
            ),
            // A list of skills that a prompt waits for.
            concat!(
                r#"{"id":0,"result":{}}"#,
                "\n",
                r#"{"id":1,"result":{"thread":{"id":"t"}}}"#,
                "\n",
                r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"/a"}]}}"#,
                "\n",
                r#"{"id":-1,"result":{"data":"%"}}"#,
                "\n",
                r#"{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"u","status":"completed"}}}"#,
            ),
            // The end of a call that never started, and an ID that is too long,
            // of a call and of a question.
            r#"{"method":"item/completed","params":{"threadId":"t","item":{"type":"mcpToolCall","id":"c3","result":"%"}}}"#,
            r#"{"method":"item/completed","params":{"threadId":"t","item":{"type":"mcpToolCall","id":"%"}}}"#,
            r#"{"method":"item/fileChange/requestApproval","id":"%"}"#,
        ],
        words: &[
            "%",
            "{",
            "}",
            "[",
            "]",
            ",",
            ":",
            "\"",
            "\\\"",
            "\\u0069",
            "\n",
            "\"c1\"",
            "\"c2\"",
            "\"id\":\"c1\",",
            "\"type\":\"fileChange\",",
            "\"threadId\":\"t\",",
            "\"method\":\"item/started\",",
            "\"method\":\"item/completed\",",
            "\"method\":\"item/fileChange/requestApproval\",",
            "\"id\":5,",
        ],
    },
    Target {
        name: "ap-mcp",
        check: |input| {
            app_input(input);
        },
        corpus: &[
            "",
            concat!(
                r#"{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"#,
                modern!(),
                "}}\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"#,
                modern!(),
                "}}\n",
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"click","arguments":{"x":1,"y":2},"#,
                modern!(),
                "}}\n",
            ),
            concat!(
                r#"{"jsonrpc":"2.0","id":"i","method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"screenshot"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"windows"}}"#,
                "\n",
            ),
            concat!(
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"launch","arguments":{"command":["x"]}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
            ),
            // As many calls as are carried out at once, and one more.
            concat!(four!(four!(slow_call!())), slow_call!()),
            // A batch, one that a step stops, and one that calls an agent.
            concat!(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"batch","arguments":{"steps":[{"name":"click","arguments":{"x":1,"y":2}},{"name":"type","arguments":{"text":"h"}},{"name":"screenshot"}]}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"batch","arguments":{"steps":[{"name":"pointer_move","arguments":{"x":1280,"y":2}},{"name":"windows"}]}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"batch","arguments":{"steps":[{"name":"list_agents"}]}}}"#,
                "\n",
            ),
            // The tools that call agents, which an app doesn't get.
            concat!(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_agents"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"start_agent","arguments":{"agent":"a","prompt":"p"}}}"#,
                "\n",
            ),
            // Not JSON, not UTF-8, empty, and no message.
            "{\n\u{ff}\n\n[]\n{\"jsonrpc\":\"2.0\",\"id\":null,\"method\":\"ping\"}\n",
            // A line just past 4 MiB, and the next, which is served.
            concat!(
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
                four!(four!(four!(concat!(run!(), run!())))),
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
                "\n",
            ),
            // An app's answer, an unknown method, and an unknown version.
            concat!(
                r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"resources/list"}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":3,"method":"ping","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"1"}}}"#,
                "\n",
            ),
        ],
        words: &[
            "\n",
            run!(),
            "{",
            "}",
            "[",
            "]",
            ",",
            "\u{ff}",
            "\"jsonrpc\":\"2.0\",",
            "\"id\":1,",
            "\"id\":\"1\",",
            "\"id\":null,",
            "\"method\":\"tools/call\",",
            "\"method\":\"ping\",",
            "\"params\":",
            "\"arguments\":",
            "\"steps\":",
            "{\"name\":\"screenshot\"}",
            "{\"name\":\"stop_agent\",\"arguments\":{\"run\":\"r\"}}",
            concat!(modern!(), ","),
            "2025-11-25",
            "2025-06-18",
            slow_call!(),
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":4}}\n",
        ],
    },
    Target {
        name: "ap-mcp-answer",
        check: |input| {
            answer_input(input);
        },
        corpus: &[
            "",
            "\x01\0\0\0\x13",
            "\x01\0\0\0\x16",
            // A window, a capture, a UI tree, and the window of a launch.
            concat!(
                "\x19\0\0\0\x19\x01\0\0\0\u{ff}\u{ff}\u{ff}\u{ff}\x02\0\0\0",
                "\u{80}\x02\0\0\u{c8}\0\0\0\x01t\0a",
                "\x01\0\0\0\x13",
            ),
            "\x05\0\0\0\x12\u{89}PNG\x03\0\0\0\x12\r\n\x01\0\0\0\x13",
            "\x03\0\0\0\x21{}\x01\0\0\0\x13",
            "\x05\0\0\0\x1e\x03\0\0\0\x01\0\0\0\x13",
            // The guest's refusal.
            "\x0f\0\0\0\x14no window here",
            // The longest PNG and UI tree, and each that is a byte longer.
            concat!(longest!("\x12"), "\x01\0\0\0\x13"),
            concat!(longest!("\x12"), "\x02\0\0\0\x12a\x01\0\0\0\x13"),
            concat!(longest!("\x21"), "\x01\0\0\0\x13"),
            concat!(longest!("\x21"), "\x02\0\0\0\x21a\x01\0\0\0\x13"),
            // The most windows, and one more.
            concat!(most_windows!(), "\x01\0\0\0\x13"),
            concat!(most_windows!(), window!(), "\x01\0\0\0\x13"),
            // A change, a command that fails, and a run that does, as they
            // come from the run.
            "\x03\x05\0\0\0\x01\0\0\0\x13\x05\x01\0\0\0\0",
            "\x05\x01\0\0\0\x01",
            "\x06\x04\0\0\0\x7dwhy",
        ],
        words: &[
            "\0\0\0",
            "\x01\0\0\0\x13",
            "\x01\0\0\0\x16",
            "\x02\0\0\0\x12a",
            "\x02\0\0\0\x21a",
            "\x05\0\0\0\x1e\x03\0\0\0",
            "\x0f\0\0\0\x14no window here",
            concat!("\x01\u{80}\0\0\x21", run!()),
            window!(),
            run!(),
            "\x03\x05\0\0\0",
            "\x05\x01\0\0\0\0",
            "\x18\0\0@\0",
            "\u{ff}\u{ff}\u{ff}\u{ff}",
            "\u{80}",
        ],
    },
];

/// The files beside the manifest in the plugin check's source, which the
/// corpus's manifests name.
const PLUGIN_FILES: [(&str, &str); 14] = [
    ("skills/s/SKILL.md", "---\nname: s\ndescription: d\n---\n"),
    (
        "skills/get-started/SKILL.md",
        "---\nname: get-started\ndescription: d\n---\n",
    ),
    (
        "skills/setup/SKILL.md",
        "---\nname: setup\ndescription: d\n---\n",
    ),
    (
        "extra-skills/x/SKILL.md",
        "---\nname: x\ndescription: d\n---\n",
    ),
    ("commands/status.md", ""),
    ("agents/reviewer.md", "---\nname: reviewer\n---\n"),
    ("hooks/hooks.json", r#"{"hooks": {"Stop": [{}]}}"#),
    ("hooks/session.json", r#"{"hooks": {"SessionStart": [{}]}}"#),
    ("hooks/tools.json", r#"{"hooks": {"PreToolUse": [{}]}}"#),
    (
        "config/extra-hooks.json",
        r#"{"hooks": {"PostToolUse": [{}]}}"#,
    ),
    (".mcp.json", r#"{"mcpServers": {"m": {"command": "x"}}}"#),
    (
        "mcp.json",
        r#"{"$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
            "mcpServers": {"p": {"type": "stdio", "command": "x"}}}"#,
    ),
    (".app.json", r#"{"apps": {}}"#),
    ("server.js", ""),
];

/// The TLS client hello in the name check's corpus.
const HELLO: &str = "\x16\x03\x01\x00\x57\x01\x00\x00\x53\x03\x03\x00\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b\x0c\x0d\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f\x00\x00\x02\x13\x01\x01\x00\x00\x28\x00\x00\x00\x15\x00\x13\x00\x00\x10\x68\x6f\x73\x74\x2e\x61\x70\x2e\x69\x6e\x74\x65\x72\x6e\x61\x6c\x00\x0d\x00\x04\x00\x02\x04\x03\x00\x2b\x00\x03\x02\x03\x04";

/// Reads `input` as an Agentfile, and checks it against what its harness's
/// adapter keeps, as `ap build` does.
fn agentfile_input(input: &str) -> Result<Vec<agentfile::Instruction>, Vec<agentfile::Error>> {
    agentfile::parse_for(input, ap::adapter::reserved)
}

/// Feeds `input` through the allowed-tool splitter and the per-harness MCP
/// tool-reference checker across all harnesses, registered sets, and `ap`
/// offerings, asserting that formatted tool names round-trip cleanly.
fn mcp_tools_input(input: &str) -> usize {
    let harnesses = [
        agentfile::Harness::Claude,
        agentfile::Harness::Codex,
        agentfile::Harness::Antigravity,
        agentfile::Harness::OpenCode,
    ];
    let offerings = [
        Offered {
            computer: false,
            agents: false,
        },
        Offered {
            computer: true,
            agents: false,
        },
        Offered {
            computer: false,
            agents: true,
        },
        Offered {
            computer: true,
            agents: true,
        },
    ];
    let split = extensions::skill::split_tools(input);
    let mut checked = 0usize;
    for harness in harnesses {
        let mut registered = BTreeSet::new();
        for (plugin, server) in [
            (None, "notes"),
            (None, "my.notes"),
            (None, "a__b"),
            (Some("tools"), "jot"),
            (Some("my.tools"), "jot"),
        ] {
            registered.insert(ap::adapter::mcp_server_name(harness, plugin, server));
        }
        // Round-trip invariant: a tool name formatted for a registered server
        // never triggers an issue, and an `ap` tool triggers one iff unoffered.
        let sample = ap::adapter::mcp_tool_name(harness, Some("my.tools"), "jot", "note");
        assert_eq!(
            ap::adapter::check_mcp_tool(harness, &sample, None, &registered, offerings[0]),
            None,
            "registered tool {sample:?} flagged under {harness:?}"
        );
        let ap_agent = ap::adapter::mcp_tool_name(harness, None, guest::mcp::NAME, "list_agents");
        assert!(
            ap::adapter::check_mcp_tool(harness, &ap_agent, None, &registered, offerings[0])
                .is_some(),
            "unoffered {ap_agent:?} missed under {harness:?}"
        );
        assert_eq!(
            ap::adapter::check_mcp_tool(harness, &ap_agent, None, &registered, offerings[2]),
            None,
            "offered {ap_agent:?} flagged under {harness:?}"
        );
        for offered in offerings {
            let _ = ap::adapter::check_mcp_tool(harness, input, None, &registered, offered);
            let _ =
                ap::adapter::check_mcp_tool(harness, input, Some("tools"), &registered, offered);
            for tool in &split {
                let _ = ap::adapter::check_mcp_tool(harness, tool, None, &registered, offered);
                let _ =
                    ap::adapter::check_mcp_tool(harness, tool, Some("tools"), &registered, offered);
                checked += 1;
            }
        }
    }
    checked
}

/// Reads `input` as a whole `SKILL.md`, and again as the YAML of its front
/// matter. Returns whether the reader took that YAML, and so whether it was
/// compared with yaml-rust2's loader.
fn skill_input(input: &str) -> bool {
    let read =
        |text: &str| extensions::skill::find("fuzz", ["SKILL.md"], &[], |_| Ok(text.as_bytes()));
    let _ = read(input);
    if input.lines().any(|line| line.trim_end().starts_with("---")) {
        return false;
    }
    let yaml = format!("{input}\n");
    let Ok(skills) = read(&format!("---\n{yaml}---\n")) else {
        return false;
    };
    let [skill] = skills.as_slice() else {
        panic!("one SKILL.md read as {} skills", skills.len());
    };
    assert_eq!(skill.name, "fuzz");
    assert!((1..=1024).contains(&skill.description.chars().count()));
    same_skill(skill, &yaml);
    true
}

/// Whatever the reader took, yaml-rust2's loader must read as one mapping,
/// with the same text for each key the reader took, and in `metadata`.
fn same_skill(skill: &extensions::skill::Skill, yaml: &str) {
    use yaml_rust2::Yaml;
    // The reader refuses a top-level key that it saw before as text. The
    // loader also compares keys inside a value that the reader skips, and
    // compares each by what it resolves to, so `1` and `01` are one key.
    let documents = match yaml_rust2::YamlLoader::load_from_str(yaml) {
        Err(e) if e.info().ends_with(": duplicated key in mapping") => return,
        documents => documents
            .unwrap_or_else(|e| panic!("the reader took YAML that yaml-rust2 refuses: {e}")),
    };
    let [Yaml::Hash(mapping)] = documents.as_slice() else {
        panic!("the reader took YAML that isn't one mapping: {documents:?}");
    };
    let text = |key: &str| match mapping.get(&Yaml::String(key.to_string())) {
        Some(Yaml::String(text)) => Some(text.clone()),
        _ => None,
    };
    for (key, ours) in [
        ("name", Some(&skill.name)),
        ("description", Some(&skill.description)),
        ("license", skill.license.as_ref()),
        ("compatibility", skill.compatibility.as_ref()),
        ("allowed-tools", skill.allowed_tools.as_ref()),
    ] {
        if let Some(theirs) = text(key) {
            assert_eq!(ours, Some(&theirs), "`{key}`");
        }
        if ours.is_some() {
            let key = Yaml::String(key.to_string());
            assert!(mapping.contains_key(&key), "the loader has no `{key:?}`");
        }
    }
    if let Some(Yaml::Hash(metadata)) = mapping.get(&Yaml::String("metadata".to_string())) {
        for (key, value) in metadata {
            if let (Yaml::String(key), Yaml::String(value)) = (key, value) {
                assert_eq!(skill.metadata.get(key), Some(value), "`metadata.{key}`");
            }
        }
    }
}

/// Reads `input` as Claude Code's and Codex's `.mcp.json`, and as an
/// `mcp.json`. Returns whether the Agent Plugins reader took it, and whether
/// Codex's did, and so which readers were compared with Claude Code's.
fn mcp_input(input: &str) -> (bool, bool) {
    use extensions::mcp::{self, Format};
    let read = |format: Format| mcp::find([format.file()], format, |_| Ok(input.as_bytes()));
    let claude = read(Format::ClaudeCode);
    let plugins = read(Format::AgentPlugins).map(|(_, plugins)| {
        same_servers(claude.map(|(_, servers)| servers), plugins);
    });
    let codex = read(Format::Codex).map(|(_, codex)| as_claude_code(input, codex));
    (plugins.is_ok(), codex.is_ok())
}

/// Each server that Codex takes from `input` as `codex` is one that Claude
/// Code reads the same way, once it is spelled as Claude Code spells it:
/// `type` is `http` when the server has a `url` and no `command` or `type`,
/// and `streamable-http` for `streamable_http`, `headers` stands in place of
/// `http_headers`, and there is no `null`, which Codex reads as no value.
/// Other keys stay, because both readers skip them.
fn as_claude_code(input: &str, codex: Vec<extensions::mcp::Server>) {
    use extensions::json::{self, Layout, Value};
    use extensions::mcp::{self, Format};
    let value = json::parse(input).expect("Codex took it");
    let wrapper = value.get("mcpServers");
    let servers = wrapper.unwrap_or(&value);
    let mut file = Vec::new();
    for (name, entry) in servers.as_object().unwrap_or_default() {
        let entry = entry.as_object().unwrap_or_default();
        let has = |key: &str| entry.iter().any(|(k, v)| k == key && *v != Value::Null);
        let http = Value::String("http".to_string());
        let mut members = Vec::new();
        if has("url") && !has("command") && !has("type") {
            members.push(("type".to_string(), http));
        }
        for (key, value) in entry {
            match (key.as_str(), value) {
                (_, Value::Null) | ("headers", _) => {}
                ("http_headers", _) => members.push(("headers".to_string(), value.clone())),
                ("type", Value::String(kind)) if kind == "streamable_http" => {
                    let kind = Value::String("streamable-http".to_string());
                    members.push((key.clone(), kind));
                }
                _ => members.push((key.clone(), value.clone())),
            }
        }
        file.push((name.clone(), Value::Object(members)));
    }
    let mut file = Value::Object(file);
    if wrapper.is_some() {
        file = Value::Object(vec![("mcpServers".to_string(), file)]);
    }
    let text = json::text(&file, Layout::Compact);
    let claude = mcp::find([".mcp.json"], Format::ClaudeCode, |_| Ok(text.as_bytes()));
    same_servers(claude.map(|(_, servers)| servers), codex);
}

/// Each server that Agent Plugins or Codex takes is one that Claude Code
/// reads the same way, except for `cwd` and for what Codex gives by a
/// variable's name, which Claude Code has no keys for. So Claude Code must read
/// what the other reads, as the same servers.
fn same_servers(
    mut claude: Result<Vec<extensions::mcp::Server>, extensions::mcp::Error>,
    mut other: Vec<extensions::mcp::Server>,
) {
    use extensions::mcp::Transport;
    let mut claude_s = claude.iter_mut().flatten();
    for server in &mut other {
        let given = std::mem::take(&mut server.by_name).given;
        if let Transport::Stdio { cwd, .. } = &mut server.transport {
            *cwd = None;
        }
        let same = claude_s.next();
        if let Transport::Stdio { env, .. } = &mut server.transport {
            // One that `env` sets isn't given by name, so Claude Code has none.
            for name in &given {
                assert_eq!(env.remove(name), Some(format!("${{{name}}}")));
            }
            continue;
        }
        // A header by name takes the place of a static one, in any case.
        for server in std::iter::once(server).chain(same) {
            if let Transport::Http { headers, .. } = &mut server.transport {
                headers.retain(|key, _| !given.iter().any(|name| name.eq_ignore_ascii_case(key)));
            }
        }
    }
    match claude {
        Ok(claude) => assert_eq!(claude, other, "the readers differ"),
        Err(error) => panic!("Claude Code's reader refuses what the other takes: {error}"),
    }
}

/// Reads `input` as each of the three manifests, in a plugin that has no
/// other. With one manifest, the target harness can't change what is read,
/// so both targets must read it the same way. Returns how many of the three
/// the reader took.
fn plugin_input(input: &str) -> usize {
    use extensions::plugin::{self, CLAUDE_CODE, CODEX, ROOT};
    let mut took = 0;
    for manifest in [CLAUDE_CODE, ROOT, CODEX] {
        let read = |target| {
            let paths = PLUGIN_FILES.iter().map(|(path, _)| *path);
            plugin::read("fuzz", paths.chain([manifest]), target, |path| {
                let file = PLUGIN_FILES.iter().find(|(name, _)| *name == path);
                Ok(file.map_or(input, |(_, text)| text).as_bytes())
            })
        };
        match (
            read(agentfile::Harness::Claude),
            read(agentfile::Harness::Codex),
        ) {
            (Ok(claude), Ok(codex)) => {
                assert_eq!(claude, codex, "the targets read {manifest} differently");
                took += 1;
            }
            (Err(claude), Err(codex)) => assert_eq!(
                claude.to_string(),
                codex.to_string(),
                "the targets refuse {manifest} differently"
            ),
            (claude, codex) => panic!("one target read {manifest}: {claude:?}, {codex:?}"),
        }
    }
    took
}

/// Reads `input` as each format's marketplace manifest, and again with
/// spaces after it, to one byte longer than [`extensions::mcp::MAX_FILE`].
/// Returns how many formats took `input`.
fn marketplace_input(input: &str) -> usize {
    use extensions::marketplace::{self, Format};
    let mut took = 0;
    for format in [Format::ClaudeCode, Format::Codex] {
        let read = |bytes: Vec<u8>| marketplace::read(format, |_| Ok(bytes));
        let mut long = input.as_bytes().to_vec();
        long.resize(long.len().max(extensions::mcp::MAX_FILE + 1), b' ');
        too_long(read(long));
        if let Ok(entries) = read(input.as_bytes().to_vec()) {
            inside(&entries);
            for components in entries.iter().filter_map(|entry| entry.components.as_ref()) {
                merges(components);
            }
            took += 1;
        }
    }
    took
}

/// The manifest that `components` make of a small plugin gives no key twice,
/// and isn't too long to read.
fn merges(components: &extensions::plugin::Components) {
    let files = [
        (extensions::plugin::CLAUDE_CODE, r#"{"name": "own"}"#),
        ("agents/a.md", "A"),
        ("commands/a.md", "A"),
        ("commands/x/b.md", "B"),
        (
            "hooks/hooks.json",
            r#"{"hooks": {"Stop": [{"hooks": []}]}}"#,
        ),
    ];
    for files in [&files[..], &files[1..]] {
        let paths = files.iter().map(|(path, _)| *path);
        let open = |path: &str| {
            let found = files.iter().find(|(file, _)| *file == path);
            Ok(found.expect("a file of the plugin").1.as_bytes())
        };
        let target = agentfile::Harness::Claude;
        let merged = components.merge(target, paths.clone(), open);
        if let Ok(Some(merged)) = merged {
            let manifest = extensions::json::object(&merged.manifest, usize::MAX);
            let manifest = manifest.expect("the merged manifest is an object");
            assert_eq!(manifest.repeated(), None, "{components:?}");
            let read = merged.read("fuzz", paths, target, open);
            let problem = extensions::plugin::Problem::TooLong;
            if let Err(extensions::plugin::Error::Invalid { problem: found, .. }) = read {
                assert_ne!(found, problem, "{components:?}");
            }
        }
    }
}

/// The reader refuses a manifest longer than [`extensions::mcp::MAX_FILE`]
/// for its length, whatever its bytes say, so it parses none of them.
fn too_long(read: Result<Vec<extensions::marketplace::Entry>, extensions::marketplace::Error>) {
    use extensions::marketplace::{Error, Problem};
    match read {
        Err(Error::Invalid {
            problem: Problem::TooLong,
            ..
        }) => {}
        other => panic!("the reader parsed a manifest that is too long: {other:?}"),
    }
}

/// Each directory in `entries` is inside the marketplace, or the git
/// repository that the entry names, as [`extensions::marketplace::Source`]
/// says: the root, which is empty, or parts below it, none of them empty, `.`,
/// or `..`.
fn inside(entries: &[extensions::marketplace::Entry]) {
    for entry in entries {
        let dir = match &entry.source {
            extensions::marketplace::Source::Path(dir) => Some(dir),
            extensions::marketplace::Source::Git(remote) => remote.subdirectory.as_ref(),
            _ => None,
        };
        if let Some(dir) = dir {
            let below = dir.split('/').all(|part| !matches!(part, "" | "." | ".."));
            let name = &entry.name;
            assert!(
                dir.is_empty() || below,
                "`{name}` leaves the marketplace: {dir:?}"
            );
        }
    }
}

/// How deeply our JSON reader lets arrays and objects nest, as `MAX_DEPTH`
/// in `crates/extensions/src/json.rs` says.
const JSON_DEPTH: usize = 64;

/// Sends `input` as a request to open a URL, and asks about it as `ap run`
/// does. Returns whether it was asked about.
fn open_input(input: &str) -> bool {
    let mut wire = Vec::new();
    let sent = ToHost::Open(input.as_bytes().to_vec());
    sent.write(&mut wire).unwrap();
    assert_eq!(ToHost::read(&mut wire.as_slice()).unwrap(), Some(sent));
    let asked = ap::approval::Opening::default().ask(input.as_bytes());
    same_open(input, asked.as_deref());
    asked.is_some()
}

/// Whether `asked`, the question `ap run` asks about `input`, or none, is
/// the one it should ask. Whatever iri-string reads, `ap` asks about only a
/// URL of RFC 3986's characters that starts with `https://` and a host, and
/// names no user. Where iri-string reads the URL, `ap` asks exactly when
/// iri-string finds those. A URL iri-string refuses, with a port that isn't
/// a number for example, may still be asked about, because a browser reads
/// it by other rules anyway.
fn same_open(input: &str, asked: Option<&str>) {
    let allowed =
        |byte: u8| byte.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=%".contains(&byte);
    let characters = input.bytes().all(allowed);
    let authority = input
        .strip_prefix("https://")
        .and_then(|rest| rest.split(['/', '?', '#']).next());
    if let Some(question) = asked {
        let host = authority.filter(|authority| !authority.contains('@'));
        assert!(
            characters && host.is_some_and(|host| !host.is_empty()),
            "ap asked {input:?}"
        );
        let shown = agentfile::print_argument(input);
        assert!(question.ends_with(&shown), "ap asked {question:?}");
    }
    let theirs = iri_string::types::UriStr::new(input).ok();
    if let Some(uri) = theirs.filter(|_| characters && input.starts_with("https://")) {
        let parts = uri.authority_components();
        let host = parts.as_ref().map(|parts| parts.host());
        let user = parts.as_ref().and_then(|parts| parts.userinfo());
        assert_eq!(
            asked.is_some(),
            host.is_some_and(|host| !host.is_empty()) && user.is_none(),
            "{input:?}: ap {asked:?}, iri-string's host {host:?} and user {user:?}"
        );
    }
}

/// Reads `input` as a URL you said yes to, for the callback it names, as
/// `ap run` does, and sends the guest the request to connect to its port.
/// Then reads `input` as the payload of such a request, as the guest does.
/// Returns whether it named a callback.
fn callback_input(input: &str) -> bool {
    let ours = ap::approval::callback(input);
    same_callback(input, ours);
    if let Some(port) = ours {
        let mut wire = Vec::new();
        ToGuest::Connect(port).write(&mut wire).unwrap();
        assert_eq!(
            ToGuest::read(&mut wire.as_slice()).unwrap(),
            Some(ToGuest::Connect(port))
        );
    }
    let mut tagged = Vec::new();
    ToGuest::Connect(0).write(&mut tagged).unwrap();
    let mut wire = u32::try_from(input.len() + 1)
        .unwrap()
        .to_le_bytes()
        .to_vec();
    wire.push(tagged[4]);
    wire.extend_from_slice(input.as_bytes());
    match ToGuest::read(&mut wire.as_slice()) {
        Ok(Some(ToGuest::Connect(port))) => {
            assert_eq!(port.to_le_bytes(), input.as_bytes(), "{input:?}");
        }
        Ok(other) => panic!("{input:?} read as {other:?}"),
        Err(_) => assert_ne!(input.len(), 2, "{input:?}"),
    }
    ours.is_some()
}

/// Whether `ours`, the host path that `ap` reads from `uri`, a link that a
/// client sent, is the one iri-string reads: the path of a `file:` URI with
/// no host but `localhost`, which starts with `/`, with each escape decoded.
/// A path that decodes to bytes that aren't UTF-8 is none. Text that a URI
/// can't hold where it is, such as a space, a `[` in a path, or a second
/// `#`, reads as its escape would. Where iri-string
/// refuses `uri` even so, `ap` never reads past a broken escape in the path.
fn same_file_path(uri: &str, ours: Option<&str>) {
    use iri_string::percent_encode::decode::decode_whatwg_bytes;
    use iri_string::types::UriReferenceStr;
    // RFC 3986 allows these in a path, a query, and a fragment, and `%`
    // starts an escape. Only the first `#` starts the fragment.
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"-._~:/?#@!$&'()*+,;=%".contains(&b);
    let mut fragment = false;
    let escaped: String = (uri.bytes())
        .map(|b| {
            let kept = allowed(b) && !(fragment && b == b'#');
            fragment |= b == b'#';
            match kept {
                true => char::from(b).to_string(),
                false => format!("%{b:02X}"),
            }
        })
        .collect();
    let Ok(parsed) = UriReferenceStr::new(&escaped) else {
        let path = uri.split(['?', '#']).next().unwrap_or_default();
        let broken = path.match_indices('%').any(|(at, _)| {
            let hex = path.as_bytes().get(at + 1..at + 3);
            !hex.is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
        });
        assert!(
            !broken || ours.is_none(),
            "{uri:?}: control read {ours:?} past a broken escape"
        );
        return;
    };
    let file = parsed
        .scheme_str()
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file"));
    let local = parsed
        .authority_str()
        .is_none_or(|host| host.is_empty() || host.eq_ignore_ascii_case("localhost"));
    let path = parsed.path_str();
    let theirs = (file && local && path.starts_with('/'))
        .then(|| {
            decode_whatwg_bytes(path.as_bytes())
                .into_bytes()
                .into_owned()
        })
        .and_then(|decoded| String::from_utf8(decoded).ok());
    assert!(
        ours == theirs.as_deref(),
        "{uri:?}: control {ours:?}, iri-string {theirs:?}"
    );
}

/// Whether `ours`, the callback `ap` reads in `input`, is the one it should
/// read. iri-string finds the query, and decodes each escape, and the pairs
/// are split as WHATWG's `application/x-www-form-urlencoded` parser splits
/// them: on `&`, then at the first `=`, with `+` for a space, and a pair
/// with no `=` as a name with an empty value. The first `redirect_uri`
/// counts, and iri-string reads its value: `http` to `localhost` or
/// `127.0.0.1` with a port and no user, in any case but the address's.
/// Where iri-string refuses `input`, or that value, as a URI, `ap` may still
/// read a port, as a browser would.
fn same_callback(input: &str, ours: Option<u16>) {
    use iri_string::percent_encode::decode::decode_whatwg_bytes;
    use iri_string::types::{UriReferenceStr, UriStr};
    let Ok(uri) = UriReferenceStr::new(input) else {
        return;
    };
    let form = |text: &str| {
        decode_whatwg_bytes(text.replace('+', " ").as_bytes())
            .into_bytes()
            .into_owned()
    };
    let value = uri.query_str().and_then(|query| {
        query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| match pair.find('=') {
                Some(at) => (form(&pair[..at]), form(&pair[at + 1..])),
                None => (form(pair), Vec::new()),
            })
            .find(|(name, _)| name == b"redirect_uri")
    });
    let Some((_, value)) = value else {
        assert_eq!(
            ours, None,
            "ap read a callback in {input:?}, which names none"
        );
        return;
    };
    // Whatever iri-string reads, a callback is a value that starts so.
    let http = value
        .get(..7)
        .is_some_and(|start| start.eq_ignore_ascii_case(b"http://"));
    assert!(
        http || ours.is_none(),
        "ap read {ours:?} in {input:?}, past its redirect_uri"
    );
    let Ok(redirect) = String::from_utf8(value) else {
        return;
    };
    let Ok(redirect) = UriStr::new(&redirect) else {
        return;
    };
    let theirs = redirect.authority_components().and_then(|parts| {
        let host = parts.host();
        let local = host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1";
        let port = parts.port()?;
        let numeric = !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit());
        let http = redirect.scheme_str().eq_ignore_ascii_case("http");
        if !(http && local && numeric && parts.userinfo().is_none()) {
            return None;
        }
        port.parse::<u16>().ok().filter(|port| *port != 0)
    });
    assert_eq!(
        ours, theirs,
        "ap read {ours:?} in {input:?}: the redirect {redirect}"
    );
}

/// The session in the corpus of the `session` target, and the directory
/// it is in.
const SESSION_ID: &str = "0b5c3a52-8f4e-4c41-9d1e-6f0a2b7c9e13";
const SESSION_IN: &str = "/home/agent/project";

/// Reads `input` as the start of a session's file, as `ap run --resume`
/// does, as Claude Code's and as Codex's, each named for [`SESSION_ID`].
/// Returns whether each took it as that session in [`SESSION_IN`].
fn session_input(input: &str) -> (bool, bool) {
    use agentfile::Harness::{Claude, Codex};
    let read = |harness, name: String| {
        let id = ap::adapter::session(harness, name.as_bytes(), input.as_bytes(), SESSION_IN);
        assert!(id.as_ref().is_none_or(|id| id == SESSION_ID), "{id:?}");
        id.is_some()
    };
    let claude = read(Claude, format!("{SESSION_ID}.jsonl"));
    let codex = read(
        Codex,
        format!("rollout-2026-12-01T10-00-00-{SESSION_ID}.jsonl"),
    );
    same_session(input, claude, codex);
    (claude, codex)
}

/// Whether serde_json, reading the lines of `input` by each harness's
/// format, finds the session the reader found, `claude` and `codex`. Where
/// serde_json takes a line that the JSON reader refuses, such as one nested
/// past its depth, or one that names a member twice, which serde_json reads
/// as the last, the session reader refuses it, so only a session it found
/// is checked.
fn same_session(input: &str, claude: bool, codex: bool) {
    use serde_json::Value;
    let complete = &input[..input.rfind('\n').map_or(0, |at| at + 1)];
    let lines: Vec<Option<Value>> = (complete.split_inclusive('\n'))
        .map(|line| serde_json::from_str(line).ok().filter(Value::is_object))
        .collect();
    let text =
        |value: &Value, name: &str| value.get(name).and_then(Value::as_str).map(str::to_owned);
    let theirs_claude = (|| {
        for line in &lines {
            let line = line.as_ref()?;
            if text(line, "type")? != "user" {
                continue;
            }
            return Some(
                text(line, "sessionId")? == SESSION_ID && text(line, "cwd")? == SESSION_IN,
            );
        }
        None
    })()
    .unwrap_or(false);
    let theirs_codex = (|| {
        let first = lines.first()?.as_ref()?;
        let payload = first.get("payload")?;
        Some(
            text(first, "type")? == "session_meta"
                && text(payload, "id")? == SESSION_ID
                && text(payload, "cwd")? == SESSION_IN
                && payload.get("source")?.is_string(),
        )
    })()
    .unwrap_or(false);
    // Only the lines each harness's rule reads count: Claude Code's up to
    // its first message from you, and Codex's first.
    let refuses = |line: &str| {
        let twice = |value: &extensions::json::Value| {
            (value.as_object()).is_some_and(|members| extensions::json::repeated(members).is_some())
        };
        extensions::json::parse(line)
            .is_none_or(|value| twice(&value) || value.get("payload").is_some_and(twice))
    };
    let user = |line: &Option<Value>| {
        (line.as_ref())
            .and_then(|line| line.get("type"))
            .and_then(Value::as_str)
            == Some("user")
    };
    let read_by_claude = lines.iter().position(user).map_or(usize::MAX, |at| at + 1);
    let refused_claude = complete
        .split_inclusive('\n')
        .take(read_by_claude)
        .any(refuses);
    let refused_codex = complete.split_inclusive('\n').take(1).any(refuses);
    for (harness, ours, theirs, refused) in [
        ("Claude Code", claude, theirs_claude, refused_claude),
        ("Codex", codex, theirs_codex, refused_codex),
    ] {
        assert!(
            ours == theirs || (theirs && refused),
            "the session readers differ for {harness}: ours {ours}, serde_json's {theirs}"
        );
    }
}

/// Reads `input` with our JSON reader and with serde_json, and what ours
/// read, written in each layout, with both. Returns whether ours took it.
fn json_input(input: &str) -> bool {
    use extensions::json::{self, Layout};
    let ours = json::parse(input);
    same_json(ours.as_ref(), input);
    let written = json::string(input);
    let read: String = serde_json::from_str(&written).unwrap();
    assert_eq!(read, input, "{written}");
    let Some(ours) = ours else {
        return false;
    };
    for layout in [Layout::Compact, Layout::Spaced, Layout::Indented] {
        let written = json::text(&ours, layout);
        assert_eq!(json::parse(&written).as_ref(), Some(&ours), "{written}");
        let theirs = serde_json::from_str(&written).unwrap_or_else(|error| {
            panic!("serde_json refuses what the writer wrote: {written}: {error}")
        });
        same_value(&ours, &theirs);
    }
    true
}

/// serde_json takes `theirs` as the JSON our reader read as `ours`, and reads
/// the same value, unless it nests deeper than [`JSON_DEPTH`], which ours
/// refuses. With `arbitrary_precision`, serde_json also reads an object
/// whose one member is named `$serde_json::private::Number` as a number,
/// which a generated input is unlikely to reach.
fn same_json(ours: Option<&extensions::json::Value>, theirs: &str) {
    match (ours, serde_json::from_str(theirs)) {
        (Some(ours), Ok(value)) => {
            assert!(depth(theirs) <= JSON_DEPTH, "the reader took JSON too deep");
            same_value(ours, &value);
        }
        (None, Ok(value)) => assert!(
            depth(theirs) > JSON_DEPTH,
            "the reader refuses JSON that serde_json takes: {value}"
        ),
        (Some(ours), Err(error)) => {
            panic!("the reader takes JSON that serde_json refuses: {ours:?}, {error}")
        }
        (None, Err(_)) => {}
    }
}

/// How many arrays and objects nest at the deepest point of `json`. It reads
/// the text, because serde_json's value drops each member of a repeated name
/// but the last. In what isn't JSON, a `]` or a `}` that ends nothing counts
/// for nothing.
fn depth(json: &str) -> usize {
    let (mut open, mut deepest) = (0usize, 0);
    let (mut in_string, mut escaped) = (false, false);
    for byte in json.bytes() {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            _ if in_string => {}
            b'[' | b'{' => {
                open += 1;
                deepest = deepest.max(open);
            }
            b']' | b'}' => open = open.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

/// A number's text as serde_json keeps it with `arbitrary_precision`, which
/// writes its exponent as `e` and a sign.
fn kept(number: &str) -> String {
    match number.split_once(['e', 'E']) {
        Some((base, exponent)) if exponent.starts_with(['+', '-']) => format!("{base}e{exponent}"),
        Some((base, exponent)) => format!("{base}e+{exponent}"),
        None => number.to_string(),
    }
}

/// A repeated name is the one allowed difference: ours keeps each member,
/// and serde_json keeps the value of the last one.
fn same_value(ours: &extensions::json::Value, theirs: &serde_json::Value) {
    use extensions::json::Value as Ours;
    use serde_json::Value as Theirs;
    match (ours, theirs) {
        (Ours::Null, Theirs::Null) => {}
        (Ours::Bool(ours), Theirs::Bool(theirs)) if ours == theirs => {}
        (Ours::Number(ours), Theirs::Number(theirs)) if kept(ours) == theirs.to_string() => {}
        (Ours::String(ours), Theirs::String(theirs)) if ours == theirs => {}
        (Ours::Array(ours), Theirs::Array(theirs)) if ours.len() == theirs.len() => {
            for (ours, theirs) in ours.iter().zip(theirs) {
                same_value(ours, theirs);
            }
        }
        (Ours::Object(ours), Theirs::Object(theirs))
            if ours.iter().all(|(name, _)| theirs.contains_key(name)) =>
        {
            for (name, theirs) in theirs {
                let last = ours.iter().rev().find(|(ours, _)| ours == name);
                let Some((_, ours)) = last else {
                    panic!("the JSON readers differ: no `{name}` in ours");
                };
                same_value(ours, theirs);
            }
        }
        _ => panic!("the JSON readers differ: {ours:?} and {theirs}"),
    }
}

/// Reads `input` as an ACP message. What ours takes, ours writes on one line
/// and reads back the same, and ACP's own types read what ours wrote as ours
/// reads it. A result is read as the answer to each method it can be, and
/// each answer is checked the same way. Returns whether ours took it.
fn acp_input(input: &str) -> bool {
    let Ok(message) = acp::read(input.as_bytes()) else {
        return false;
    };
    let (method, answers) = match &message {
        acp::Message::Request { request, .. } => (Some(request.method()), Vec::new()),
        acp::Message::Notification(notification) => (Some(notification.method()), Vec::new()),
        acp::Message::Response { id, result } => {
            let answers = (acp::Method::ALL.iter())
                .filter_map(|method| {
                    let answer = acp::Answer::read(*method, result.as_ref().ok()?).ok()?;
                    assert_eq!(answer.method(), *method);
                    let result = Ok(answer.value());
                    Some((
                        *method,
                        acp::Message::Response {
                            id: id.clone(),
                            result,
                        },
                    ))
                })
                .collect();
            // An error answers any method, and ACP's types read it alike.
            (result.is_err().then_some(acp::Method::Initialize), answers)
        }
    };
    let written = same_acp(&message);
    if let Some(method) = method {
        same_as_theirs(method, &written);
    }
    for (method, answered) in answers {
        let written = same_acp(&answered);
        let acp::Message::Response {
            result: Ok(result), ..
        } = acp::read(written.as_bytes()).unwrap()
        else {
            unreachable!("an answer is a result");
        };
        let Ok(answer) = acp::Answer::read(method, &result) else {
            panic!("ours refuses the answer it wrote: {written}");
        };
        assert_eq!(answer.value(), result, "{written}");
        same_as_theirs(method, &written);
    }
    true
}

/// What ours writes of `message`, which is on one line, and which ours
/// reads back as `message`.
fn same_acp(message: &acp::Message) -> String {
    let written = (message.write())
        .unwrap_or_else(|refusal| panic!("ours refuses to write what it read: {refusal:?}"));
    assert!(!written.contains('\n'), "{written}");
    assert_eq!(
        acp::read(written.as_bytes()).as_ref(),
        Ok(message),
        "{written}"
    );
    written
}

/// `value`, with each number written as a whole number when it is one, and
/// otherwise as serde_json writes a float. Ours keeps a number's text in a
/// raw value, such as a tool's input, and ACP's types write some numbers
/// anew, as `0` for `-0`.
fn canonical(value: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Number(number) => match (number.as_i64(), number.as_u64(), number.as_f64()) {
            (Some(whole), _, _) => Value::from(whole),
            (None, Some(whole), _) => Value::from(whole),
            (None, None, Some(0.0)) => Value::from(0),
            (None, None, Some(float)) => {
                serde_json::Number::from_f64(float).map_or(Value::Null, Value::Number)
            }
            (None, None, None) => Value::Number(number),
        },
        Value::Array(values) => Value::Array(values.into_iter().map(canonical).collect()),
        Value::Object(members) => Value::Object(
            members
                .into_iter()
                .map(|(name, value)| (name, canonical(value)))
                .collect(),
        ),
        other => other,
    }
}

/// What ACP's own types write of `written`, a message that ours wrote, which
/// they must take. This build's serde_json keeps the text of a whole number
/// past `u64`, which those types can't hold, so they get it as the float that
/// serde_json reads it as elsewhere.
fn by_theirs(method: acp::Method, written: &str) -> serde_json::Value {
    let json = canonical(serde_json::from_str(written).unwrap());
    theirs::written(method, &json.to_string())
        .unwrap_or_else(|error| panic!("ACP's types refuse what ours wrote: {written}: {error}"))
}

/// ACP's own types take `written`, a message that ours wrote, and ours reads
/// what they write of it as it reads `written`, but for the text of a number
/// in a raw value. A client's MCP servers and system prompt are left out,
/// because ours keeps them as the client sent them, and checks only that
/// each is an object.
fn same_as_theirs(method: acp::Method, written: &str) {
    match acp::read(written.as_bytes()) {
        Ok(acp::Message::Request {
            request: acp::Request::NewSession(new),
            ..
        }) if !new.mcp_servers.is_empty() || new.system_prompt.is_some() => return,
        Ok(acp::Message::Request {
            request: acp::Request::LoadSession(load),
            ..
        }) if !load.mcp_servers.is_empty() || load.system_prompt.is_some() => return,
        _ => {}
    }
    let rewritten = canonical(by_theirs(method, written)).to_string();
    let read = |text: &str| match acp::read(text.as_bytes()) {
        Ok(acp::Message::Response {
            id,
            result: Ok(result),
        }) => (
            Ok(acp::Message::Response {
                id,
                result: Ok(acp::Value::Null),
            }),
            acp::Answer::read(method, &result).ok(),
        ),
        message => (message, None),
    };
    let json = canonical(serde_json::from_str(written).unwrap());
    assert_eq!(
        read(&rewritten),
        read(&json.to_string()),
        "ours reads ACP's {rewritten} unlike {written}"
    );
}

/// The share that [`on_host`] checks each file against.
fn work() -> control::Share {
    control::Share {
        guest: "/home/agent/work".into(),
        host: "/srv/work".into(),
    }
}

/// The host of the `control` target. Its store holds `coder`, it has no run,
/// it can't start `missing`, and each run it starts shares `/home/agent/work`
/// from `/srv/work`.
struct ControlHost(AtomicU64);

impl control::Host for ControlHost {
    type Run = ControlRun;

    fn agents(&self) -> Vec<acp::AgentInfo> {
        let coder = acp::AgentInfo {
            name: "coder".into(),
            harness: "fake".into(),
        };
        vec![coder]
    }

    fn runs(&self) -> Vec<acp::RunInfo> {
        Vec::new()
    }

    fn start(&self, start: &control::Start) -> Result<control::Started<ControlRun>, acp::Error> {
        if start.agent == "missing" {
            let message = "no agent missing".into();
            let code = acp::Error::INVALID_PARAMS;
            return Err(acp::Error {
                code,
                message,
                data: None,
            });
        }
        Ok(control::Started {
            name: format!("run{}", self.0.fetch_add(1, Ordering::Relaxed) + 1),
            shares: vec![work()],
            policy: agentfile::Policy {
                default: agentfile::Sign::Deny,
                rules: Vec::new(),
            },
            credential: control::Credential::Unkept,
            run: ControlRun,
        })
    }

    fn warn(&self, _: &str) {}
}

/// A run of the `control` target, which the target drives itself, so the
/// connection's effects on it need do nothing.
struct ControlRun;

impl control::Run for ControlRun {
    fn send(&self, _: &str) {}

    fn receive(&self) -> Result<control::Received, String> {
        Err("the target ends each run itself".into())
    }

    fn answer(&self, _: u32, _: &[u8]) {}

    fn stop(&self) {}
}

/// What the `control` target has seen of a connection.
#[derive(Default)]
struct Connected {
    /// Every session the connection started, and those whose runs go on, the
    /// oldest first.
    started: BTreeSet<String>,
    live: Vec<String>,
    /// How many requests the client sent with each ID but `null`, and how
    /// many answers the server wrote.
    asked: BTreeMap<String, usize>,
    answered: BTreeMap<String, usize>,
    /// The URI of each link in the client's prompts, and how many links a
    /// run got that the server rewrote.
    links: BTreeSet<String>,
    rewritten: usize,
}

/// Feeds a connection of the control API's server the lines of `input`. Each
/// line comes from the client, but one that starts with `>`, which the
/// newest session's run sends, and one that starts with `!`, which ends the
/// oldest session's run. An input that starts with `@` is a connection of
/// `ap acp`, which runs `coder`. The client and each run get lines that
/// `acp::read` takes. The client gets only updates and questions about
/// sessions it started, with each file inside the share, and answers.
/// Once it hangs up and each run has ended, each request it sent has been
/// answered once. A run gets only prompts, cancels, and answers to its
/// questions, and each link in a prompt is as the client sent it, or inside
/// the share. Returns how many sessions started, and how many links the
/// server rewrote.
fn control_input(input: &str) -> (usize, usize) {
    let host = ControlHost(AtomicU64::new(0));
    let (agent, input) = match input.strip_prefix('@') {
        Some(input) => (Some("coder"), input),
        None => (None, input),
    };
    let mut connection = control::Connection::new(agent);
    let mut served = Connected::default();
    for line in input.split('\n') {
        let effects = if let Some(sent) = line.strip_prefix('>') {
            let Some(session) = served.live.last() else {
                continue;
            };
            connection.from_run(&session.clone(), sent.as_bytes())
        } else if let Some(why) = line.strip_prefix('!') {
            if served.live.is_empty() {
                continue;
            }
            let session = served.live.remove(0);
            connection.ended(&session, why)
        } else {
            let message = acp::read(line.as_bytes());
            let id = match &message {
                Ok(acp::Message::Request { id, .. })
                | Err(
                    acp::Refusal::UnknownMethod { id: Some(id), .. }
                    | acp::Refusal::Invalid { id: Some(id), .. },
                ) => Some(id),
                _ => None,
            };
            if let Some(id) = id.filter(|id| **id != acp::Id::Null) {
                *served.asked.entry(format!("{id:?}")).or_default() += 1;
            }
            if let Ok(acp::Message::Request {
                request: acp::Request::Prompt { prompt, .. },
                ..
            }) = &message
            {
                served.links.extend(links(prompt).cloned());
            }
            // No path is on your host, so what is there changes nothing.
            let files = (message.as_ref())
                .map(|sent| control::linked_files(sent, |_| Err(ErrorKind::NotFound.into())))
                .unwrap_or_default();
            connection.from_client(message, &files)
        };
        served.perform(&host, &mut connection, effects);
    }
    let effects = connection.hang_up();
    served.perform(&host, &mut connection, effects);
    for session in std::mem::take(&mut served.live) {
        let effects = connection.ended(&session, "stopped");
        served.perform(&host, &mut connection, effects);
    }
    assert_eq!(served.answered, served.asked, "{input:?}");
    (served.started.len(), served.rewritten)
}

impl Connected {
    fn perform(
        &mut self,
        host: &ControlHost,
        connection: &mut control::Connection<ControlRun>,
        effects: Vec<control::Effect<ControlRun>>,
    ) {
        for effect in effects {
            match effect {
                control::Effect::Write(line) => self.client_gets(&line),
                control::Effect::Send(_, line) => self.run_gets(&line),
                control::Effect::Agents(id) | control::Effect::Runs(id) => self.answers(&id),
                control::Effect::Warn(_) => {}
                control::Effect::Start(id, start) => {
                    let started = control::Host::start(host, &start);
                    let effects = connection.started(id, start, started);
                    self.perform(host, connection, effects);
                }
                control::Effect::Relay(session, _) => {
                    assert!(self.started.insert(session.clone()), "{session} again");
                    self.live.push(session);
                }
                control::Effect::Stop(_) => {}
            }
        }
    }

    fn answers(&mut self, id: &acp::Id) {
        if *id != acp::Id::Null {
            *self.answered.entry(format!("{id:?}")).or_default() += 1;
        }
    }

    fn client_gets(&mut self, written: &str) {
        let message = &read_line(written);
        let session = |session_id: &String| {
            assert!(self.started.contains(session_id), "{written}");
        };
        match message {
            acp::Message::Notification(acp::Notification::Update { session_id, update }) => {
                session(session_id);
                update_on_host(update, written);
            }
            acp::Message::Request {
                request: acp::Request::RequestPermission(asked),
                ..
            } => {
                session(&asked.session_id);
                let call = &asked.tool_call;
                on_host(call.locations.as_ref(), call.content.as_ref(), written);
            }
            acp::Message::Response { id, .. } => self.answers(id),
            _ => panic!("the client gets {written}"),
        }
    }

    /// Checks that a run gets only a prompt, a cancel, or an answer to its
    /// question, and that each link in a prompt is one the client sent, or
    /// is at a guest path inside the share.
    fn run_gets(&mut self, written: &str) {
        match read_line(written) {
            acp::Message::Request {
                request: acp::Request::Prompt { prompt, .. },
                ..
            } => {
                for uri in links(&prompt).filter(|uri| !self.links.contains(*uri)) {
                    assert!(in_share(uri, "/home/agent/work"), "{uri} in {written}");
                    self.rewritten += 1;
                }
            }
            acp::Message::Notification(acp::Notification::Cancel { .. }) => {}
            acp::Message::Response {
                result: Ok(result), ..
            } => {
                let answer = acp::Answer::read(acp::Method::RequestPermission, &result);
                assert!(answer.is_ok(), "{written}");
            }
            _ => panic!("a run gets {written}"),
        }
    }
}

/// The URI of each link in `prompt`.
fn links(prompt: &[acp::Content]) -> impl Iterator<Item = &String> {
    prompt.iter().filter_map(|content| match content {
        acp::Content::Link { uri, .. } => Some(uri),
        _ => None,
    })
}

/// Checks each file that `update` names, as [`on_host`] does.
fn update_on_host(update: &acp::SessionUpdate, written: &str) {
    match update {
        acp::SessionUpdate::ToolCall(call) => {
            on_host(Some(&call.locations), Some(&call.content), written);
        }
        acp::SessionUpdate::ToolCallUpdate(call) => {
            on_host(call.locations.as_ref(), call.content.as_ref(), written);
        }
        _ => {}
    }
}

/// Checks that each file that a tool call names is inside the share, at its
/// host path.
fn on_host(
    locations: Option<&Vec<acp::Location>>,
    content: Option<&Vec<acp::ToolContent>>,
    written: &str,
) {
    let diffs = content.into_iter().flatten().filter_map(|item| match item {
        acp::ToolContent::Diff { path, .. } => Some(path),
        acp::ToolContent::Content(_) => None,
    });
    let found = locations
        .into_iter()
        .flatten()
        .map(|location| &location.path);
    for path in found.chain(diffs) {
        assert!(in_share(path, "/srv/work"), "{path} in {written}");
    }
}

/// Whether `path` is `share` or a path inside it, with no `.`, `..`, or
/// empty name. One `/` can end it, as a directory's path can.
fn in_share(path: &str, share: &str) -> bool {
    let path = path.strip_suffix('/').unwrap_or(path);
    path.strip_prefix(share).is_some_and(|rest| {
        rest.is_empty()
            || rest
                .strip_prefix('/')
                .is_some_and(|names| !names.split('/').any(|name| matches!(name, "" | "." | "..")))
    })
}

/// The message on `line`, which a client or a run gets.
fn read_line(line: &str) -> acp::Message {
    assert!(!line.contains('\n'), "{line}");
    acp::read(line.as_bytes()).unwrap_or_else(|refusal| panic!("{refusal:?}: {line}"))
}

/// The tag of a frame that holds one ACP message, either way, as
/// `crates/guest/src/protocol.rs` names it.
const ACP_TAG: u8 = b'#';

/// Reads `input` as frames, first as the host reads what the guest sends,
/// and then as the guest reads what the host sends, each until a frame is
/// refused. An ACP message and a session that are read write back as
/// themselves, and a frame is refused as too large exactly when its header
/// says more than its tag's limit. Returns how many ACP messages, sessions,
/// and frames too large it read.
fn acp_frames_input(input: &str) -> (usize, usize, usize) {
    let mut read = (0, 0, 0);
    let mut wire = input.as_bytes();
    loop {
        let header = wire;
        match ToHost::read(&mut wire) {
            Ok(Some(ToHost::Acp(message))) => {
                assert!(message.len() <= MAX_ACP, "{input:?}");
                let sent = ToHost::Acp(message);
                let mut again = Vec::new();
                sent.write(&mut again).unwrap();
                assert_eq!(ToHost::read(&mut again.as_slice()).unwrap(), Some(sent));
                read.0 += 1;
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(error) => {
                read.2 += usize::from(too_large(header, &error, input));
                break;
            }
        }
    }
    let mut wire = input.as_bytes();
    loop {
        let header = wire;
        match ToGuest::read(&mut wire) {
            Ok(Some(sent @ (ToGuest::Acp(_) | ToGuest::Session(..)))) => {
                match &sent {
                    ToGuest::Acp(message) => {
                        assert!(message.len() <= MAX_ACP, "{input:?}");
                        read.0 += 1;
                    }
                    _ => read.1 += 1,
                }
                let mut again = Vec::new();
                sent.write(&mut again).unwrap();
                assert_eq!(ToGuest::read(&mut again.as_slice()).unwrap(), Some(sent));
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(error) => {
                read.2 += usize::from(too_large(header, &error, input));
                break;
            }
        }
    }
    read
}

/// Whether `error`, which refused the frame at the start of `wire`, says it
/// is too large, which it does exactly when the frame's header says more
/// than an ACP message's frame holds, or more than any other's once its tag
/// is there to read.
fn too_large(wire: &[u8], error: &ProtocolError, input: &str) -> bool {
    let length = wire
        .first_chunk::<4>()
        .map(|header| u32::from_le_bytes(*header) as usize);
    let tag = wire.get(4).filter(|_| length > Some(0));
    let limit = match tag {
        Some(&ACP_TAG) | None => 1 + MAX_ACP,
        Some(_) => MAX_BODY,
    };
    let over = length.is_some_and(|length| length > limit);
    match error {
        ProtocolError::TooLarge(said) => {
            assert!(over && Some(*said) == length, "{said} for {input:?}");
            true
        }
        _ => {
            assert!(!over, "{error:?} for {input:?}");
            false
        }
    }
}

/// Parses an optional `@...` configuration line for [`pass_through_input`].
fn pass_through_config(line: &str) -> PassThroughConfig {
    let mut config = PassThroughConfig::default();
    for token in line.split_whitespace() {
        if token == "reject" {
            config.reject_permissions = true;
        } else if token == "servers" {
            config.servers = Some(Servers {
                config: "/config".to_owned(),
                started: "/started".to_owned(),
            });
        } else if let Some(auth) = token.strip_prefix("auth=")
            && !auth.is_empty()
        {
            config.auth_method = Some(auth.to_owned());
        } else if let Some(mode) = token.strip_prefix("mode=")
            && !mode.is_empty()
        {
            config.mode = Some(mode.to_owned());
        } else if let Some(name) = token.strip_prefix("signed-out=")
            && !name.is_empty()
        {
            config.signed_out_error = Some(name.to_owned());
        } else if let Some(rest) = token.strip_prefix("id:")
            && let Some((key, value)) = rest.split_once('=')
            && !key.is_empty()
        {
            config.config_options.push(ConfigSetting {
                key: ConfigKey::Id(key.to_owned()),
                value: value.to_owned(),
            });
        } else if let Some(rest) = token.strip_prefix("cat:")
            && let Some((key, value)) = rest.split_once('=')
            && !key.is_empty()
        {
            config.config_options.push(ConfigSetting {
                key: ConfigKey::Category(key.to_owned()),
                value: value.to_owned(),
            });
        }
    }
    config
}

/// Checks that `config`, which `header` gave, reaches the guest as it left the
/// host. It can be refused only when `header` holds a NUL or is longer than
/// one text may be.
fn config_crosses(header: &str, config: &PassThroughConfig) {
    let start = Start {
        argv: vec![b"h".to_vec()],
        env: Vec::new(),
        directory: b"/w".to_vec(),
        shares: Vec::new(),
        files: Vec::new(),
        absent_files: Vec::new(),
        authority: Vec::new(),
        transcripts: None,
        servers: None,
        session_files: None,
        replay: None,
        prompt: None,
        terminal: None,
    };
    let sent = ToGuest::Session(start, Driver::PassThrough(config.clone()));
    let mut wire = Vec::new();
    match sent.write(&mut wire) {
        Ok(()) => assert_eq!(ToGuest::read(&mut wire.as_slice()).unwrap(), Some(sent)),
        Err(error) => assert!(
            header.contains('\0') || header.len() > MAX_TEXT,
            "{error:?} for {header:?}"
        ),
    }
}

/// Plays `input` through the pass-through driver a line at a time, and then
/// ends the host's input, unless a line that is just `>!` ended it earlier.
/// An optional first line starting with `@` configures [`PassThroughConfig`],
/// which [`config_crosses`] also sends over the wire. A line that is just `~`
/// ends the wait for the harness's servers. Any other line that starts with
/// `>` is a message from the host, which sends none once its input ends, and
/// any other line is the harness's output, [`deepened`], which comes in two
/// parts, as [`pass_through_outlined`] says if it is too long or too deep, or
/// if [`whole_pairs`] leaves it with a name twice.
/// Returns how many messages reached the host, and whether the session
/// failed.
fn pass_through_input(input: &str) -> (usize, bool) {
    let mut lines = input.split('\n').peekable();
    let config = match lines.peek().and_then(|line| line.strip_prefix('@')) {
        Some(header) => {
            let config = pass_through_config(header);
            config_crosses(header, &config);
            lines.next();
            config
        }
        None => PassThroughConfig::default(),
    };
    let reject_permissions = config.reject_permissions;
    let (mut driver, sent) = guest::session::PassThrough::new("/work", config);
    let mut passed = PassedThrough {
        reject_permissions,
        ..PassedThrough::default()
    };
    passed.check(input, sent);
    for line in lines {
        let sent = match line.strip_prefix('>') {
            _ if line == "~" => driver.servers_started(),
            Some(_) if passed.host_ended => continue,
            Some("!") => {
                passed.host_ended = true;
                driver.host_ended()
            }
            Some(message) => {
                passed.host_sends(message);
                driver.host_message(message.as_bytes())
            }
            None => {
                let full = deepened(line);
                let (first, second) = full.as_bytes().split_at(full.len() / 2);
                let mut sent = driver.harness_output(first);
                sent.extend(driver.harness_output(&[second, b"\n"].concat()));
                let whole = whole_pairs(&full);
                if outlined(&full) {
                    pass_through_outlined(&whole_pairs(line), &whole, sent, &passed)
                } else if let Some(read) = same_names(&full, &whole) {
                    pass_through_outlined(&read, &read, sent, &passed)
                } else {
                    passed.harness_says(&whole, &sent);
                    sent
                }
            }
        };
        passed.check(input, sent);
    }
    if !passed.host_ended {
        passed.host_ended = true;
        passed.check(input, driver.host_ended());
    }
    assert!(passed.ended || !passed.opened, "{input:?}");
    (passed.reached, passed.failed)
}

/// `line`, with as many spaces as a message may have bytes for its first `%`.
fn lengthened(line: &str) -> String {
    match line.split_once('%') {
        Some((before, after)) => [before, &" ".repeat(acp::MAX_MESSAGE), after].concat(),
        None => line.to_owned(),
    }
}

/// `line`, as [`lengthened`] and then [`nested`] give it.
fn deepened(line: &str) -> String {
    nested(&lengthened(line))
}

/// `line`, with arrays that nest deeper than the JSON reader goes for each
/// `^`.
fn nested(line: &str) -> String {
    let arrays = "[".repeat(JSON_DEPTH) + &"]".repeat(JSON_DEPTH);
    line.replace('^', &arrays)
}

/// Whether `line` is too long for a message, or nests too deep to read.
fn outlined(line: &str) -> bool {
    line.len() > acp::MAX_MESSAGE || depth(line) > JSON_DEPTH
}

/// `line`, for which [`outlined`] holds, as a reader with no limit reads it,
/// unless it names a member twice. Each value that is deeper than any that a
/// driver names is `0` here.
fn unlimited(line: &str) -> Option<acp::Value> {
    let message = extensions::json::object(shallow(line).as_bytes(), usize::MAX).ok()?;
    message.repeated().is_none().then_some(message)
}

/// `json` with U+FFFD for each half of a surrogate pair that an escape writes
/// without the other, as [`String::from_utf16_lossy`] reads a run of escapes.
fn whole_pairs(json: &str) -> String {
    let unit = |json: &str| {
        let digits = json.strip_prefix("\\u")?.get(..4)?;
        let hex = digits.bytes().all(|byte| byte.is_ascii_hexdigit());
        hex.then(|| u16::from_str_radix(digits, 16).unwrap())
    };
    let (mut whole, mut rest) = (String::new(), json);
    while let Some(at) = rest.find('\\') {
        whole.push_str(&rest[..at]);
        rest = &rest[at..];
        let (run, mut units) = (rest, Vec::new());
        while let Some(unit) = unit(rest) {
            units.push(unit);
            rest = &rest[6..];
        }
        if units.is_empty() {
            let end = rest.char_indices().nth(2).map_or(rest.len(), |(at, _)| at);
            whole.push_str(&rest[..end]);
            rest = &rest[end..];
        }
        let read = String::from_utf16_lossy(&units);
        for (at, (unit, read)) in units.iter().zip(read.encode_utf16()).enumerate() {
            whole.push_str(match *unit == read {
                true => &run[6 * at..][..6],
                false => "\\ufffd",
            });
        }
    }
    whole + rest
}

/// What a driver can read of `line` if `whole`, which is what [`whole_pairs`]
/// gives for it, names a member twice, as [`without_replaced`] says. It has no
/// `%` or `^`, which mean something else to [`deepened`], and is at least as
/// long as `line`, so that it is no shorter than an ID that `line` has.
fn same_names(line: &str, whole: &str) -> Option<String> {
    let message = extensions::json::object(whole.as_bytes(), usize::MAX).ok()?;
    let same = whole != line && message.repeated().is_some();
    same.then(|| {
        let read = extensions::json::Layout::Compact;
        let read = extensions::json::text(&without_replaced(message), read);
        let read = read.replace('%', "\\u0025").replace('^', "\\u005e");
        format!("{read:<width$}", width = line.len())
    })
}

/// `value` without each member whose name holds U+FFFD, which no driver reads,
/// so that two that [`whole_pairs`] gave one name don't hide the rest.
fn without_replaced(value: acp::Value) -> acp::Value {
    match value {
        acp::Value::Array(values) => {
            acp::Value::Array(values.into_iter().map(without_replaced).collect())
        }
        acp::Value::Object(members) => acp::Value::Object(
            (members.into_iter())
                .filter(|(name, _)| !name.contains('\u{fffd}'))
                .map(|(name, value)| (name, without_replaced(value)))
                .collect(),
        ),
        value => value,
    }
}

/// `json` with `0` for each array or object that more than half of
/// [`JSON_DEPTH`] others hold, so that the JSON reader takes it.
fn shallow(json: &str) -> String {
    let mut kept = String::new();
    let (mut open, mut in_string, mut escaped) = (0usize, false, false);
    for char in json.chars() {
        let mut keeps = open <= JSON_DEPTH / 2;
        match char {
            _ if escaped => escaped = false,
            '\\' if in_string => escaped = true,
            '"' => in_string = !in_string,
            _ if in_string => {}
            '[' | '{' => {
                open += 1;
                if keeps && open > JSON_DEPTH / 2 {
                    kept.push('0');
                    keeps = false;
                }
            }
            ']' | '}' => open = open.saturating_sub(1),
            _ => {}
        }
        if keeps {
            kept.push(char);
        }
    }
    kept
}

/// The ID of each request of the harness's that `sent` answers, as JSON, where
/// `sent` is what a translating driver sent for a line that is too long or
/// too deep. Each answer is a no. The harness gets nothing else but the next
/// prompt, and the host is asked nothing.
fn refused(input: &str, sent: &[guest::session::Out]) -> Vec<String> {
    let answer = |line: &[u8]| {
        let answer = extensions::json::object(line.trim_ascii_end(), usize::MAX).unwrap();
        let prompts = text(answer.get("type")) == Some("user")
            || text(answer.get("method")) == Some("turn/start");
        if prompts {
            return None;
        }
        // Claude Code's answers name the request in what they hold.
        let (id, said) = match answer.get("response") {
            Some(response) => (response.get("request_id"), response.get("response")),
            None => (answer.get("id"), answer.get("result")),
        };
        // An error has nothing here.
        let said = said.map(|said| extensions::json::line(said).unwrap());
        let no = said.is_none_or(|said| {
            said.starts_with(r#"{"behavior":"deny","#)
                || said.starts_with(r#"{"action":"decline""#)
                || said == r#"{"decision":"decline"}"#
                || said == r#"{"permissions":{},"scope":"turn"}"#
                || said == r#"{"answers":{}}"#
        });
        assert!(no, "{answer:?} for {input:?}");
        id.and_then(extensions::json::line)
    };
    (sent.iter())
        .filter_map(|out| match out {
            guest::session::Out::Harness(line) => answer(line),
            guest::session::Out::Host(message) => {
                let asks = matches!(acp::read(message), Ok(acp::Message::Request { .. }));
                assert!(!asks, "a question the host can't see in {input:?}");
                None
            }
            _ => None,
        })
        .collect()
}

/// The ID of each tool call that `sent` gives a status, and that status, where
/// `sent` is what a translating driver sent for a line that is too long or
/// too deep. It says nothing else of the call, whose start showed more.
/// [`refused`] reads what the harness gets, and the caller's own check the
/// answer to a prompt.
fn statuses(sent: &[guest::session::Out]) -> Vec<(String, acp::ToolStatus)> {
    let status = |out: &guest::session::Out| {
        let message = match out {
            guest::session::Out::Host(message) => message,
            guest::session::Out::Harness(_) | guest::session::Out::End => return None,
            _ => panic!("{out:?} for a line that is too long"),
        };
        let update = match acp::read(message) {
            Ok(acp::Message::Notification(acp::Notification::Update { update, .. })) => update,
            Ok(acp::Message::Response { .. }) => return None,
            _ => panic!("{out:?} for a line that is too long"),
        };
        match update {
            acp::SessionUpdate::ToolCallUpdate(call) => {
                let status = call.status.unwrap();
                let only = acp::ToolCallUpdate {
                    id: call.id.clone(),
                    status: Some(status),
                    ..acp::ToolCallUpdate::default()
                };
                assert_eq!(call, only);
                Some((call.id, status))
            }
            _ => None,
        }
    };
    sent.iter().filter_map(status).collect()
}

/// Returns what reaches the host of what the pass-through driver `sent` for
/// `full`, which is `line` from the harness, [`deepened`], and for which
/// [`outlined`] holds or which [`same_names`] gives, and the failure of the
/// session: only the ID and status of the call that a `tool_call_update` gives
/// a status, if the harness has named its session, an error for an answer to a
/// prompt, a failure for one to a request of the driver's own, and nothing for
/// any other message. `passed` says what the driver has asked and sent before.
/// The harness gets the one answer to a request, a no to a permission request
/// and an error to any other, unless its ID leaves an answer no room. The
/// driver doesn't check that all of such a line is JSON, or JSON-RPC, so one
/// that isn't may get an answer, give a status, or be an answer too.
fn pass_through_outlined(
    line: &str,
    full: &str,
    sent: Vec<guest::session::Out>,
    passed: &PassedThrough,
) -> Vec<guest::session::Out> {
    let (harness, host): (Vec<_>, Vec<_>) =
        (sent.into_iter()).partition(|out| matches!(out, guest::session::Out::Harness(_)));
    let mut updates = Vec::new();
    // The prompt that each error answers, and `None` for a failed session.
    let mut ended = Vec::new();
    for out in &host {
        match out {
            guest::session::Out::Failed(_) => ended.push(None),
            guest::session::Out::Host(message) => match acp::read(message) {
                Ok(acp::Message::Response {
                    id,
                    result:
                        Err(acp::Error {
                            code: acp::Error::INTERNAL,
                            ..
                        }),
                }) => ended.push(Some(id)),
                message => updates.push(message),
            },
            other => panic!("{other:?} for {line:?}"),
        }
    }
    // The line with a gap that leaves it short enough to read, and without
    // what is too deep. An ID that changes with the gap has the gap in it, so it
    // is too long to keep.
    let short = |gap: &str| acp::read(shallow(&nested(&line.replacen('%', gap, 1))).as_bytes());
    let status = |message: &_| match message {
        Ok(acp::Message::Notification(acp::Notification::Update {
            session_id,
            update: acp::SessionUpdate::ToolCallUpdate(call),
        })) if call.status.is_some() => {
            let only = acp::ToolCallUpdate {
                id: call.id.clone(),
                status: call.status,
                ..acp::ToolCallUpdate::default()
            };
            let update = acp::Notification::Update {
                session_id: session_id.clone(),
                update: acp::SessionUpdate::ToolCallUpdate(only),
            };
            Some(Ok(acp::Message::Notification(update)))
        }
        _ => None,
    };
    let (read, wider) = (short(" "), short("  "));
    let named = passed.named && !passed.failed;
    let expected = status(&read).filter(|only| named && status(&wider).as_ref() == Some(only));
    // In a line this short, no ID is too long without the gap. A name with
    // the gap in it can be another's in only one of the two.
    if read.is_ok() && wider.is_ok() && nested(line).len() <= 4 << 10 {
        assert_eq!(updates, Vec::from_iter(expected), "{line:?}");
    } else {
        let only = |sent| status(sent).as_ref() == Some(sent);
        assert!(updates.len() <= 1 && updates.iter().all(only), "{line:?}");
    }
    let answers: Vec<_> = (harness.iter())
        .map(|out| match out {
            guest::session::Out::Harness(answer) => match acp::read(answer.trim_ascii_end()) {
                Ok(acp::Message::Response { id, result }) => (id, result.is_ok()),
                other => panic!("the harness got {other:?} for {line:?}"),
            },
            other => panic!("{other:?} for {line:?}"),
        })
        .collect();
    let has_room = |id: &acp::Id| match id {
        acp::Id::String(id) => id.len() < acp::MAX_MESSAGE,
        acp::Id::Null | acp::Id::Number(_) => true,
    };
    // A reader with no limit says what the line is.
    let message = extensions::json::object(shallow(full).as_bytes(), usize::MAX).ok();
    match message.and_then(|message| acp::Envelope::read(message).ok()) {
        Some(acp::Envelope::Request { id, method, .. }) if has_room(&id) => {
            let asked = method == acp::Method::RequestPermission.name();
            assert_eq!((answers, ended), (vec![(id, asked)], vec![]), "{line:?}");
        }
        Some(acp::Envelope::Response { id, .. }) => {
            let setup = matches!(&passed.setup, Some((_, waits)) if *waits == id);
            let expected = match setup {
                true => vec![None],
                false if passed.opened && passed.prompts.contains(&id) => vec![Some(id)],
                false => vec![],
            };
            assert_eq!((answers, ended), (vec![], expected), "{line:?}");
        }
        Some(_) => assert_eq!((answers, ended), (vec![], vec![]), "{line:?}"),
        None => assert!(answers.len() + ended.len() <= 1, "{line:?}"),
    }
    host
}

/// What each side sent the pass-through driver, and what it passed on.
#[derive(Default)]
struct PassedThrough {
    reject_permissions: bool,
    /// The IDs of the host's prompts that no answer has reached.
    prompts: Vec<acp::Id>,
    /// How many prompts and cancels the host sent that the harness didn't
    /// get.
    unsent: (usize, usize),
    /// The IDs of the harness's requests that nothing has answered.
    asked: Vec<acp::Id>,
    /// The driver's last request, by its method and ID, until the harness
    /// answers it.
    setup: Option<(acp::Method, acp::Id)>,
    /// Setup requests sent: `initialize`, `authenticate`, `session/new` count,
    /// `session/set_mode`.
    initialized: bool,
    authenticated: bool,
    new_sessions: usize,
    /// Whether the answer to `session/new` named a session, and none after it
    /// refused the driver.
    named: bool,
    mode_set: bool,
    /// Whether the harness's session has opened (a prompt, question, model, or
    /// end has crossed after setup). An update can cross before that.
    opened: bool,
    /// Whether a question, or any answer but `AUTH_REQUIRED`, reached the
    /// host.
    host_activity: bool,
    /// Whether the host's input has ended.
    host_ended: bool,
    reached: usize,
    failed: bool,
    /// Whether the harness's input has ended.
    ended: bool,
    /// Whether the driver has reported a model.
    model_reported: bool,
    /// Whether the driver has asked to wait for the harness's servers.
    awaited: bool,
}

impl PassedThrough {
    fn host_sends(&mut self, message: &str) {
        match acp::read(message.as_bytes()) {
            Ok(acp::Message::Request {
                id,
                request: acp::Request::Prompt { .. },
            }) => {
                self.prompts.push(id);
                self.unsent.0 += 1;
            }
            Ok(acp::Message::Notification(acp::Notification::Cancel { .. })) => {
                self.unsent.1 += 1;
            }
            _ => {}
        }
    }

    /// Takes a `line` of the harness's, after [`whole_pairs`], for which the
    /// driver `sent` this. An update, or a question in an open session, is
    /// passed on as it is.
    fn harness_says(&mut self, line: &str, sent: &[guest::session::Out]) {
        let read = acp::read(line.as_bytes());
        let passed_on = match &read {
            Ok(acp::Message::Notification(acp::Notification::Update { .. })) => self.named,
            Ok(acp::Message::Request {
                request: acp::Request::RequestPermission(_),
                ..
            }) => self.opened && !self.reject_permissions,
            _ => false,
        };
        if passed_on && !self.failed {
            let line = guest::session::Out::Host(line.as_bytes().to_vec());
            assert_eq!(sent, [line]);
        }
        match read {
            Ok(acp::Message::Request { id, .. })
            | Err(
                acp::Refusal::UnknownMethod { id: Some(id), .. }
                | acp::Refusal::Invalid { id: Some(id), .. },
            ) => self.asked.push(id),
            Ok(acp::Message::Response { id, result }) => {
                let answered = self.setup.take_if(|(_, waits)| *waits == id);
                match answered.map(|(method, _)| method) {
                    Some(method @ acp::Method::NewSession) => {
                        self.named =
                            result.is_ok_and(|result| acp::Answer::read(method, &result).is_ok());
                    }
                    Some(_) => self.named &= result.is_ok(),
                    None => {}
                }
            }
            _ => {}
        }
    }

    /// Checks that the host gets only a session's update, once the harness has
    /// answered `session/new`, a permission request (never when
    /// `reject_permissions` is enabled), and the answer to one of its prompts,
    /// once, and that the harness gets only valid lines of ACP in setup order
    /// followed by the host's prompts, cancels, and answers to requests it
    /// made. Its input ends once, after the host's has and its session opened.
    fn check(&mut self, input: &str, sent: Vec<guest::session::Out>) {
        for out in sent {
            match out {
                guest::session::Out::Host(message) => {
                    assert!(!self.failed, "{input:?}");
                    assert!(message.len() <= acp::MAX_MESSAGE, "{input:?}");
                    match acp::read(&message) {
                        Ok(acp::Message::Notification(acp::Notification::Update { .. })) => {
                            assert!(self.named, "{input:?}");
                        }
                        Ok(acp::Message::Request {
                            request: acp::Request::RequestPermission(_),
                            ..
                        }) => {
                            assert!(
                                self.new_sessions > 0 && !self.reject_permissions,
                                "{input:?}"
                            );
                            self.opened = true;
                            self.host_activity = true;
                        }
                        Ok(acp::Message::Response { id, result }) => {
                            answered(&mut self.prompts, &id, input);
                            let auth_required = matches!(
                                result,
                                Err(acp::Error {
                                    code: acp::Error::AUTH_REQUIRED,
                                    ..
                                })
                            );
                            if !auth_required {
                                self.host_activity = true;
                            }
                        }
                        other => panic!("the host got {other:?} from {input:?}"),
                    }
                    self.reached += 1;
                }
                guest::session::Out::Harness(line) => {
                    let Some((b'\n', message)) = line.split_last() else {
                        panic!("the harness got {line:?} from {input:?}");
                    };
                    assert!(!message.contains(&b'\n'), "{input:?}");
                    match acp::read(message) {
                        Ok(acp::Message::Request {
                            id,
                            request: acp::Request::Initialize { .. },
                        }) if !self.initialized => {
                            self.initialized = true;
                            self.setup = Some((acp::Method::Initialize, id));
                        }
                        Ok(acp::Message::Request {
                            id,
                            request: acp::Request::Authenticate { .. },
                        }) if !self.failed && self.initialized && !self.authenticated => {
                            self.authenticated = true;
                            self.setup = Some((acp::Method::Authenticate, id));
                        }
                        Ok(acp::Message::Request {
                            id,
                            request: acp::Request::NewSession(_),
                        }) if !self.failed && self.initialized && self.new_sessions < 2 => {
                            self.new_sessions += 1;
                            self.setup = Some((acp::Method::NewSession, id));
                        }
                        Ok(acp::Message::Request {
                            id,
                            request: acp::Request::SetMode { .. },
                        }) if !self.failed && self.new_sessions > 0 && !self.mode_set => {
                            self.mode_set = true;
                            self.setup = Some((acp::Method::SetMode, id));
                        }
                        Ok(acp::Message::Request {
                            id,
                            request: acp::Request::SetConfigOption { .. },
                        }) if !self.failed && self.new_sessions > 0 => {
                            self.setup = Some((acp::Method::SetConfigOption, id));
                        }
                        Ok(acp::Message::Request {
                            request: acp::Request::Prompt { .. },
                            ..
                        }) if !self.failed
                            && !self.ended
                            && self.new_sessions > 0
                            && self.unsent.0 > 0 =>
                        {
                            self.opened = true;
                            self.unsent.0 -= 1;
                        }
                        Ok(acp::Message::Notification(acp::Notification::Cancel { .. }))
                            if !self.failed
                                && !self.ended
                                && self.new_sessions > 0
                                && self.unsent.1 > 0 =>
                        {
                            self.opened = true;
                            self.unsent.1 -= 1;
                        }
                        Ok(acp::Message::Response { id, .. }) => {
                            answered(&mut self.asked, &id, input);
                        }
                        other => panic!("the harness got {other:?} from {input:?}"),
                    }
                }
                guest::session::Out::Model(_) => {
                    assert!(
                        !self.failed && !self.model_reported && self.new_sessions > 0,
                        "{input:?}"
                    );
                    self.opened = true;
                    self.model_reported = true;
                }
                guest::session::Out::End => {
                    assert!(
                        self.host_ended && !self.ended && !self.failed && self.new_sessions > 0,
                        "{input:?}"
                    );
                    self.opened = true;
                    self.ended = true;
                }
                // Once, between `session/new` and the session opening.
                guest::session::Out::Await(_) => {
                    assert!(
                        !self.failed && !self.opened && !self.awaited && self.new_sessions > 0,
                        "{input:?}"
                    );
                    self.awaited = true;
                }
                // Only a session that never opened fails, so no regular turn
                // message has reached the host (at most updates, and
                // `AUTH_REQUIRED` prompt answers).
                guest::session::Out::Failed(_) => {
                    assert!(
                        !self.failed && !self.opened && !self.host_activity,
                        "{input:?}"
                    );
                    self.failed = true;
                    self.setup = None;
                }
            }
        }
    }
}

/// Plays `input` through Claude Code's driver, as [`pass_through_input`]
/// plays it through the pass-through driver, where each line that isn't
/// the host's is Claude Code's, [`deepened`]. Returns how many messages
/// reached the host, and whether Claude Code's input ended.
fn claude_input(input: &str) -> (usize, bool) {
    let (mut driver, sent) = guest::session::start(Driver::Claude, "/work");
    let mut drove = Drove::default();
    drove.check(input, sent);
    for line in input.split('\n') {
        let sent = match line.strip_prefix('>') {
            Some(_) if drove.host_ended => continue,
            Some("!") => {
                drove.host_ended = true;
                driver.host_ended()
            }
            Some(message) => {
                drove.host_sends(message);
                driver.host_message(message.as_bytes())
            }
            None => {
                let line = deepened(line);
                let whole = whole_pairs(&line);
                drove.claude_says(&whole);
                let (first, second) = line.as_bytes().split_at(line.len() / 2);
                let mut sent = driver.harness_output(first);
                sent.extend(driver.harness_output(&[second, b"\n"].concat()));
                if outlined(&line) {
                    drove.long_line(input, &whole, &sent);
                } else if let Some(read) = same_names(&line, &whole) {
                    drove.long_line(input, &read, &sent);
                }
                sent
            }
        };
        drove.check(input, sent);
    }
    if !drove.host_ended {
        drove.host_ended = true;
        drove.check(input, driver.host_ended());
    }
    (drove.reached, drove.ended)
}

/// What each side sent Claude Code's driver, and what it sent on.
#[derive(Default)]
struct Drove {
    /// The IDs of the host's prompts that no answer has reached.
    prompts: Vec<acp::Id>,
    /// How many of the host's prompts haven't reached Claude Code, or
    /// ended without it.
    unsent: usize,
    /// The `uuid` of the prompt that reached Claude Code, until its answer
    /// reaches the host.
    turn: Option<String>,
    /// Whether Claude Code said that it started that prompt.
    started: bool,
    /// Whether Claude Code has said what became of any prompt.
    reports: bool,
    /// Whether the line that Claude Code wrote last ends that prompt, and its
    /// answer hasn't reached the host.
    ends: bool,
    /// Whether the host has cancelled since the last prompt reached Claude
    /// Code.
    cancelled: bool,
    /// Whether Claude Code has started a turn that hasn't ended, and that the
    /// driver hasn't interrupted.
    running: bool,
    /// Whether the message that the driver has now is a cancel of the host's
    /// that came with no prompt open.
    cancels_own: bool,
    /// The IDs of Claude Code's requests that nothing has answered, as JSON.
    asked: Vec<String>,
    host_ended: bool,
    reached: usize,
    /// Whether Claude Code's input has ended.
    ended: bool,
    /// Whether the driver has reported a model.
    model_reported: bool,
    /// The IDs of the calls that make a plan, which are no tool calls.
    plans: Vec<String>,
    /// Whether the driver has asked for Claude Code's commands.
    asked_first: bool,
}

impl Drove {
    /// Checks what the driver `sent` for `line`, for which [`outlined`]
    /// holds, or which [`whole_pairs`] leaves with a name twice: the status of
    /// each tool call that it ends, in order, a no to the request that it is,
    /// or the end of the turn.
    fn long_line(&mut self, input: &str, line: &str, sent: &[guest::session::Out]) {
        let ended = statuses(sent);
        let refused = refused(input, sent);
        let Some(line) = unlimited(line) else {
            // The driver can't tell that a line isn't JSON, or names a member
            // twice, in what it leaves out.
            self.asked.extend(refused);
            self.ends = (sent.iter()).any(|out| match out {
                guest::session::Out::Host(message) => {
                    matches!(acp::read(message), Ok(acp::Message::Response { .. }))
                }
                _ => false,
            });
            return;
        };
        let asked = (line.get("request").and(line.get("request_id")))
            .filter(|id| text(Some(id)).is_some_and(|id| id.len() < acp::MAX_MESSAGE))
            .filter(|_| text(line.get("type")) == Some("control_request") && !self.ended)
            .map(|id| extensions::json::line(id).unwrap());
        assert_eq!(refused, Vec::from_iter(asked.clone()), "{input:?}");
        self.asked.extend(asked);
        if text(line.get("type")) == Some("result") {
            self.ends = self.ends_at_result();
            self.running = false;
        }
        let line = Some(&line).filter(|line| text(line.get("type")) == Some("user"));
        let message = line.and_then(|line| line.get("message"));
        let content = message.and_then(|message| message.get("content"));
        let ends = (content
            .and_then(acp::Value::as_array)
            .unwrap_or_default()
            .iter())
        .filter(|block| text(block.get("type")) == Some("tool_result"))
        .filter_map(|block| {
            let id = text(block.get("tool_use_id"))?;
            let status = match block.get("is_error") {
                Some(acp::Value::Bool(true)) => acp::ToolStatus::Failed,
                _ => acp::ToolStatus::Completed,
            };
            Some((id.to_owned(), status))
        })
        .filter(|(id, _)| id.len() < acp::MAX_MESSAGE);
        let mut ended = ended.into_iter().peekable();
        for end in ends {
            if ended.next_if_eq(&end).is_none() {
                assert!(
                    self.plans.contains(&end.0),
                    "{end:?} is missing in {input:?}"
                );
            }
        }
        assert_eq!(ended.next(), None, "{input:?}");
    }

    fn host_sends(&mut self, message: &str) {
        self.cancels_own = false;
        match acp::read(message.as_bytes()) {
            Ok(acp::Message::Request {
                id,
                request: acp::Request::Prompt { .. },
            }) => {
                self.prompts.push(id);
                self.unsent += 1;
            }
            Ok(acp::Message::Notification(acp::Notification::Cancel { .. })) => {
                self.cancelled = true;
                self.cancels_own = self.turn.is_none();
            }
            _ => {}
        }
    }

    /// Whether a `result` ends the prompt that Claude Code has.
    fn ends_at_result(&self) -> bool {
        self.turn.is_some() && (self.started || !self.reports)
    }

    fn claude_says(&mut self, line: &str) {
        self.cancels_own = false;
        let Ok(message) = extensions::json::object(line.as_bytes(), acp::MAX_MESSAGE) else {
            return;
        };
        if message.repeated().is_some() {
            return;
        }
        let of_turn = |uuid| self.turn.is_some() && text(uuid) == self.turn.as_deref();
        match message.get("type").and_then(acp::Value::as_str) {
            Some("result") => {
                self.ends = self.ends_at_result();
                self.running = false;
            }
            Some("system") => self.running |= text(message.get("subtype")) == Some("init"),
            Some("assistant") => {
                let content = message.get("message").and_then(|m| m.get("content"));
                let blocks = content.and_then(acp::Value::as_array).unwrap_or_default();
                let plans = (blocks.iter())
                    .filter(|block| {
                        let name = text(block.get("name"));
                        matches!(name, Some("TodoWrite" | "TaskCreate" | "TaskUpdate"))
                    })
                    .filter_map(|block| text(block.get("id")));
                self.plans.extend(plans.map(str::to_owned));
            }
            Some("command_lifecycle") => {
                self.reports = true;
                let of_turn = of_turn(message.get("command_uuid"));
                match text(message.get("state")) {
                    Some("started") => self.started |= of_turn,
                    Some("cancelled") => self.ends = of_turn && !self.started,
                    _ => {}
                }
            }
            Some("control_response") => {
                let response = message.get("response");
                let cancelled = (response.and_then(|r| r.get("response")))
                    .and_then(|response| response.get("cancelled"));
                self.ends = cancelled == Some(&acp::Value::Bool(true))
                    && of_turn(response.and_then(|r| r.get("request_id")));
            }
            Some("control_request") => {
                if let Some(id) = message.get("request_id") {
                    self.asked.push(extensions::json::line(id).unwrap());
                }
            }
            _ => {}
        }
    }

    /// Checks that the host gets only a session's update, a permission
    /// request, and the answer to one of its prompts, once, and that Claude
    /// Code gets only a line of JSON each time: the request for its
    /// commands, once, one of the host's prompts, when it has answered the
    /// one before, a withdrawal and interrupts after a cancel, one
    /// interrupt for a cancel with no prompt open, if a turn runs, and an
    /// answer to a request it made, once. A prompt that Claude Code got
    /// ends at the line that ends it, and at no other, and one that waits
    /// ends at a cancel. Its input ends once, after the host's has, and
    /// once no prompt waits.
    fn check(&mut self, input: &str, sent: Vec<guest::session::Out>) {
        for out in sent {
            match out {
                guest::session::Out::Host(message) => {
                    assert!(message.len() <= acp::MAX_MESSAGE, "{input:?}");
                    match acp::read(&message) {
                        Ok(acp::Message::Notification(acp::Notification::Update { .. }))
                        | Ok(acp::Message::Request {
                            request: acp::Request::RequestPermission(_),
                            ..
                        }) => {}
                        Ok(acp::Message::Response { id, .. }) => {
                            answered(&mut self.prompts, &id, input);
                            match std::mem::take(&mut self.ends) {
                                true => self.turn = None,
                                false => assert!(self.cancelled, "{input:?}"),
                            }
                        }
                        other => panic!("the host got {other:?} from {input:?}"),
                    }
                    self.reached += 1;
                }
                guest::session::Out::Harness(line) => {
                    assert!(
                        !self.ended,
                        "Claude Code got {line:?} after its input ended in {input:?}"
                    );
                    let Some((b'\n', message)) = line.split_last() else {
                        panic!("Claude Code got {line:?} from {input:?}");
                    };
                    assert!(!message.contains(&b'\n'), "{input:?}");
                    let message = extensions::json::object(message, usize::MAX);
                    let message = message.unwrap_or_else(|_| panic!("{line:?} from {input:?}"));
                    let request = message.get("request");
                    let response = message.get("response");
                    match text(message.get("type")) {
                        Some("user") => {
                            assert!(
                                self.turn.is_none() && self.unsent > 0,
                                "Claude Code got a prompt during a turn, or one the host didn't send, in {input:?}"
                            );
                            self.turn = text(message.get("uuid")).map(str::to_owned);
                            assert!(self.turn.is_some(), "{input:?}");
                            self.started = false;
                            self.cancelled = false;
                            self.unsent -= 1;
                        }
                        Some("control_request")
                            if text(request.and_then(|r| r.get("subtype")))
                                == Some("initialize") =>
                        {
                            assert!(!self.asked_first, "{input:?}");
                            self.asked_first = true;
                        }
                        Some("control_request")
                            if matches!(
                                text(request.and_then(|r| r.get("subtype"))),
                                Some("cancel_async_message" | "interrupt")
                            ) =>
                        {
                            let subtype = text(request.and_then(|r| r.get("subtype")));
                            let interrupts = subtype == Some("interrupt");
                            let own = interrupts && self.cancels_own && self.running;
                            assert!(own || self.turn.is_some() && self.cancelled, "{input:?}");
                            if interrupts {
                                self.running = false;
                            }
                        }
                        Some("control_response") => {
                            let id = response.and_then(|r| r.get("request_id")).unwrap();
                            let id = extensions::json::line(id).unwrap();
                            let at = self.asked.iter().position(|asked| *asked == id);
                            let at = at.unwrap_or_else(|| {
                                panic!(
                                    "an answer to {id}, which Claude Code didn't ask, in {input:?}"
                                )
                            });
                            self.asked.remove(at);
                        }
                        _ => panic!("Claude Code got {line:?} from {input:?}"),
                    }
                }
                guest::session::Out::Model(_) => {
                    assert!(!self.model_reported, "{input:?}");
                    self.model_reported = true;
                }
                guest::session::Out::End => {
                    assert!(self.host_ended && !self.ended, "{input:?}");
                    self.ended = true;
                }
                guest::session::Out::Failed(why) => panic!("{why} from {input:?}"),
                guest::session::Out::Await(_) => panic!("Claude Code awaited from {input:?}"),
            }
        }
        assert!(!self.ends, "a prompt got no answer in {input:?}");
        // A prompt waits only behind a turn, and a cancel ends those that
        // wait, so with no turn, none waits.
        if self.turn.is_none() && self.cancelled {
            self.unsent = 0;
        }
        assert!(
            !self.host_ended || self.turn.is_some() || self.ended,
            "Claude Code's input didn't end in {input:?}"
        );
    }
}

/// The string that `value` is, if it is one.
fn text(value: Option<&acp::Value>) -> Option<&str> {
    value.and_then(acp::Value::as_str)
}

/// Takes `id` from `asked`, where it must be.
fn answered(asked: &mut Vec<acp::Id>, id: &acp::Id, input: &str) {
    let at = asked.iter().position(|asked| asked == id);
    let at = at.unwrap_or_else(|| panic!("an answer to {id:?}, which nobody asked, in {input:?}"));
    asked.remove(at);
}

/// Plays `input` through Codex's driver, as [`pass_through_input`] does
/// through the pass-through driver, with lines of Codex's app server,
/// [`deepened`], for the harness's. Returns how many messages reached the
/// host, and whether Codex's input ended.
fn codex_input(input: &str) -> (usize, bool) {
    let (mut driver, sent) = guest::session::start(Driver::Codex, "/work");
    let mut coded = Coded::default();
    coded.check(input, sent);
    for line in input.split('\n') {
        let sent = match line.strip_prefix('>') {
            Some(_) if coded.host_ended => continue,
            Some("!") => {
                coded.host_ended = true;
                driver.host_ended()
            }
            Some(message) => {
                coded.host_sends(message);
                driver.host_message(message.as_bytes())
            }
            None => {
                let line = deepened(line);
                coded.codex_says(&line);
                let (first, second) = line.as_bytes().split_at(line.len() / 2);
                let mut sent = driver.harness_output(first);
                sent.extend(driver.harness_output(&[second, b"\n"].concat()));
                if outlined(&line) {
                    coded.long_line(input, &line, &sent);
                }
                sent
            }
        };
        coded.check(input, sent);
    }
    if !coded.host_ended {
        coded.host_ended = true;
        coded.check(input, driver.host_ended());
    }
    (coded.reached, coded.ended)
}

/// What each side sent Codex's driver, and what it sent on.
#[derive(Default)]
struct Coded {
    /// The IDs of the host's prompts that no answer has reached.
    prompts: Vec<acp::Id>,
    /// The IDs of the host's prompts that wait for a turn.
    waiting: std::collections::VecDeque<acp::Id>,
    /// The ID of the prompt whose turn runs.
    running: Option<acp::Id>,
    /// Whether the host's message that the driver has now is a cancel.
    cancelling: bool,
    /// Whether the host has cancelled since the turn that runs started.
    cancelled: bool,
    /// Whether the driver has interrupted the turn that runs.
    interrupted: bool,
    /// Whether Codex has answered `initialize`, and then `thread/start`,
    /// with a result, which starts the thread.
    initialized: bool,
    opened: bool,
    /// The IDs of Codex's requests that nothing has answered, as JSON.
    asked: Vec<String>,
    /// The methods of the driver's own first requests that reached Codex.
    started: Vec<String>,
    host_ended: bool,
    reached: usize,
    /// Whether Codex's input has ended.
    ended: bool,
    failed: bool,
    /// Whether the driver has reported a model.
    model_reported: bool,
    /// The ID of the thread, once it has started.
    thread: Option<String>,
    /// The turn's tool calls that the host saw start, and that haven't ended,
    /// by ID. Each says whether it started in a line that was too long or too
    /// deep, so that the host can't see what a question about it would allow.
    open: BTreeMap<String, bool>,
    /// Whether the line that Codex wrote last was too long, or nested too deep.
    long: bool,
}

impl Coded {
    /// The item that `message` is about, if it is about the thread while a
    /// turn runs.
    fn item<'a>(&self, message: &'a acp::Value) -> Option<&'a acp::Value> {
        let params = message.get("params")?;
        let ours = self.running.is_some() && text(params.get("threadId")) == self.thread.as_deref();
        params.get("item").filter(|_| ours)
    }

    /// Checks what the driver `sent` for `line`, for which [`outlined`]
    /// holds: the status of the tool call that it ends, if the host saw that
    /// start, or a no to the request that it is.
    fn long_line(&mut self, input: &str, line: &str, sent: &[guest::session::Out]) {
        let ended = statuses(sent);
        let refused = refused(input, sent);
        let Some(line) = unlimited(line) else {
            // The driver can't tell that a line isn't JSON, or names a member
            // twice, in what it leaves out.
            self.open
                .retain(|open, _| ended.iter().all(|(id, _)| id != open));
            self.asked.extend(refused);
            return;
        };
        let id = line.get("id");
        let asked = id
            .filter(|id| match id {
                acp::Value::String(id) => id.len() < acp::MAX_MESSAGE,
                acp::Value::Number(_) => true,
                _ => false,
            })
            .filter(|_| text(line.get("method")).is_some() && !self.ended && !self.failed)
            .map(|id| extensions::json::line(id).unwrap());
        assert_eq!(refused, Vec::from_iter(asked.clone()), "{input:?}");
        self.asked.extend(asked);
        // With an ID, it is a request.
        let item = self.item(&line).filter(|_| id.is_none());
        let short = |text: &&str| text.len() < acp::MAX_MESSAGE;
        let kind = item.and_then(|item| text(item.get("type"))).filter(short);
        let id = item.and_then(|item| text(item.get("id"))).filter(short);
        let (Some(item), Some(kind), Some(id)) = (item, kind, id) else {
            assert_eq!(ended, [], "{input:?}");
            return;
        };
        let method = text(line.get("method"));
        if (method, kind) == (Some("item/started"), "fileChange") {
            assert_eq!(sent.len(), 1, "a patch that didn't start in {input:?}");
        }
        let succeeded = matches!(item.get("success"), None | Some(acp::Value::Bool(true)));
        let status = match text(item.get("status")) {
            _ if !succeeded => acp::ToolStatus::Failed,
            Some("failed" | "declined" | "interrupted") => acp::ToolStatus::Failed,
            Some("inProgress") => acp::ToolStatus::InProgress,
            _ => acp::ToolStatus::Completed,
        };
        let ends = (method == Some("item/completed"))
            .then(|| self.open.remove_entry(id))
            .flatten();
        let ends = ends.map(|(id, _)| (id, status));
        assert_eq!(ended, Vec::from_iter(ends), "{input:?}");
    }

    fn host_sends(&mut self, message: &str) {
        self.cancelling = false;
        if self.failed {
            return;
        }
        match acp::read(message.as_bytes()) {
            Ok(acp::Message::Request {
                id,
                request: acp::Request::Prompt { .. },
            }) => {
                self.prompts.push(id.clone());
                self.waiting.push_back(id);
            }
            Ok(acp::Message::Notification(acp::Notification::Cancel { .. })) => {
                self.cancelling = true;
                self.cancelled = true;
            }
            _ => {}
        }
    }

    fn codex_says(&mut self, line: &str) {
        self.cancelling = false;
        self.long = outlined(line);
        let Ok(message) = extensions::json::object(line.as_bytes(), acp::MAX_MESSAGE) else {
            return;
        };
        if self.failed || message.repeated().is_some() {
            return;
        }
        let id = message.get("id");
        // With an ID, it is a request.
        if let Some(item) = self.item(&message).filter(|_| id.is_none()) {
            let kind = text(item.get("type"));
            if text(message.get("method")) == Some("item/completed")
                && !matches!(kind, None | Some("agentMessage" | "reasoning"))
                && let Some(call) = text(item.get("id"))
            {
                self.open.remove(call);
            }
        }
        if message.get("method").is_some() {
            if let Some(id) = id {
                self.asked.push(extensions::json::line(id).unwrap());
            }
            return;
        }
        let succeeded = match (message.get("result"), message.get("error")) {
            (Some(result), None) => Some(result),
            (None, Some(_)) => None,
            _ => return,
        };
        match (self.initialized, self.opened, id.and_then(acp::integer)) {
            (false, _, Some(0)) => {
                self.initialized = succeeded.is_some();
            }
            (true, false, Some(1)) => {
                let thread = succeeded.and_then(|result| result.get("thread"));
                self.thread = text(thread.and_then(|thread| thread.get("id"))).map(str::to_owned);
                self.opened = self.thread.is_some();
            }
            _ => {}
        }
    }

    /// Checks that the host gets only a session's update, a permission
    /// request, and the answer to one of its prompts, once, and that Codex
    /// gets only a line of JSON each time: `initialize`, `initialized`,
    /// and `thread/start`, once each and in order, then requests for its
    /// skills, a turn for one of the host's prompts when no other turn
    /// runs, an interrupt of a turn the host cancelled, once, and an answer
    /// to a request it made, once. A cancel ends the prompts that wait at
    /// once. Codex's input ends once, after the host's has, once no turn
    /// runs and no prompt waits, and nothing passes either way once the
    /// thread couldn't start.
    fn check(&mut self, input: &str, sent: Vec<guest::session::Out>) {
        for out in sent {
            assert!(
                !self.failed,
                "{out:?} after the session failed in {input:?}"
            );
            match out {
                guest::session::Out::Host(message) => {
                    assert!(message.len() <= acp::MAX_MESSAGE, "{input:?}");
                    match acp::read(&message) {
                        Ok(acp::Message::Notification(acp::Notification::Update {
                            update: acp::SessionUpdate::ToolCall(call),
                            ..
                        })) if call.status == acp::ToolStatus::Pending => {
                            self.open.insert(call.id, self.long);
                        }
                        Ok(acp::Message::Notification(acp::Notification::Update { .. })) => {}
                        Ok(acp::Message::Request {
                            request: acp::Request::RequestPermission(asked),
                            ..
                        }) => assert_ne!(
                            self.open.get(&asked.tool_call.id),
                            Some(&true),
                            "a question about what the host can't see in {input:?}"
                        ),
                        Ok(acp::Message::Response { id, .. }) => {
                            answered(&mut self.prompts, &id, input);
                            let waits = self.waiting.iter().position(|waits| *waits == id);
                            match (self.cancelling, waits) {
                                (true, Some(at)) => {
                                    self.waiting.remove(at);
                                }
                                _ if self.running.as_ref() == Some(&id) => {
                                    self.running = None;
                                    self.open.clear();
                                }
                                (_, Some(at)) => {
                                    self.waiting.remove(at);
                                }
                                _ => panic!(
                                    "an answer to {id:?}, which waits for nothing, in {input:?}"
                                ),
                            }
                        }
                        other => panic!("the host got {other:?} from {input:?}"),
                    }
                    self.reached += 1;
                }
                guest::session::Out::Harness(line) => {
                    assert!(
                        !self.ended,
                        "Codex got {line:?} after its input ended in {input:?}"
                    );
                    let Some((b'\n', message)) = line.split_last() else {
                        panic!("Codex got {line:?} from {input:?}");
                    };
                    assert!(!message.contains(&b'\n'), "{input:?}");
                    let message = extensions::json::object(message, usize::MAX);
                    let message = message.unwrap_or_else(|_| panic!("{line:?} from {input:?}"));
                    match text(message.get("method")) {
                        Some(method @ ("initialize" | "initialized" | "thread/start")) => {
                            let order = ["initialize", "initialized", "thread/start"];
                            assert_eq!(order.get(self.started.len()), Some(&method), "{input:?}");
                            assert!(method == "initialize" || self.initialized, "{input:?}");
                            self.started.push(method.to_owned());
                        }
                        Some("turn/start") => {
                            assert!(
                                self.opened && self.running.is_none(),
                                "Codex got a turn during a turn, or before its thread, in {input:?}"
                            );
                            let prompt = self.waiting.pop_front();
                            let prompt = prompt
                                .unwrap_or_else(|| panic!("a turn for no prompt in {input:?}"));
                            self.running = Some(prompt);
                            self.cancelled = false;
                            self.interrupted = false;
                        }
                        Some("skills/list") => assert!(self.opened, "{input:?}"),
                        Some("turn/interrupt") => {
                            assert!(
                                self.running.is_some() && self.cancelled && !self.interrupted,
                                "{input:?}"
                            );
                            self.interrupted = true;
                        }
                        Some(_) => panic!("Codex got {line:?} from {input:?}"),
                        None => {
                            let id = message.get("id").unwrap();
                            let id = extensions::json::line(id).unwrap();
                            let at = self.asked.iter().position(|asked| *asked == id);
                            let at = at.unwrap_or_else(|| {
                                panic!("an answer to {id}, which Codex didn't ask, in {input:?}")
                            });
                            self.asked.remove(at);
                        }
                    }
                }
                guest::session::Out::Model(_) => {
                    assert!(!self.failed && !self.model_reported, "{input:?}");
                    self.model_reported = true;
                }
                guest::session::Out::End => {
                    assert!(self.host_ended && !self.ended, "{input:?}");
                    assert!(
                        self.running.is_none() && self.waiting.is_empty(),
                        "Codex's input ended during a turn in {input:?}"
                    );
                    self.ended = true;
                }
                guest::session::Out::Failed(_) => {
                    assert!(!self.opened, "{input:?}");
                    self.failed = true;
                }
                guest::session::Out::Await(_) => panic!("Codex awaited from {input:?}"),
            }
        }
        if self.cancelling {
            assert!(
                self.waiting.is_empty(),
                "a cancel left prompts waiting in {input:?}"
            );
        }
        let idle = self.running.is_none() && self.waiting.is_empty();
        assert!(
            !(self.host_ended && self.opened && idle) || self.ended,
            "Codex's input didn't end in {input:?}"
        );
    }
}

/// Feeds the lines of `input` to the reader of each harness that keeps its
/// session in a file, from the first line to the end. Returns how many
/// messages Claude Code's reader made and how often it left something out,
/// and the same for Codex's.
fn session_files_input(input: &str) -> [(usize, usize); 2] {
    let readers: [Box<dyn guest::transcript::Reader>; 2] = [
        Box::new(guest::claude_trace::Reader::default()),
        Box::new(guest::codex_trace::Reader::default()),
    ];
    readers.map(|mut reader| {
        let mut turn = 0;
        let mut events: Vec<_> = (input.split('\n'))
            .flat_map(|line| reader.feed(line.as_bytes(), &mut turn))
            .collect();
        events.extend(reader.finish());
        let all = events.len();
        let messages: Vec<Vec<u8>> = (events.into_iter())
            .filter_map(|event| match event {
                guest::transcript::Event::Acp(message) => Some(message),
                guest::transcript::Event::LeftOut => None,
            })
            .collect();
        read_turns(&messages, input);
        (messages.len(), all - messages.len())
    })
}

/// Checks that each of `messages`, which a reader in the guest made of
/// `input`, is one of a turn, and that each answer is to a prompt before it.
fn read_turns(messages: &[Vec<u8>], input: &str) {
    let mut asked = Vec::new();
    for message in messages {
        match turn_message(std::str::from_utf8(message).unwrap()) {
            acp::Message::Request { id, .. } => asked.push(id),
            acp::Message::Response { id, .. } => answered(&mut asked, &id, input),
            acp::Message::Notification(_) => {}
        }
    }
}

/// The message on `line`, which must be a turn's prompt, an update, or the
/// answer to a prompt, and which ACP's own types read as ours does.
fn turn_message(line: &str) -> acp::Message {
    let message = read_line(line);
    let method = match &message {
        acp::Message::Request { request, .. } => request.method(),
        acp::Message::Notification(notification) => notification.method(),
        acp::Message::Response { result, .. } => {
            if let Ok(result) = result {
                let answer = acp::Answer::read_with_meta(acp::Method::Prompt, result);
                assert!(answer.is_ok(), "{answer:?}: {line}");
            }
            acp::Method::Prompt
        }
    };
    assert!(
        matches!(method, acp::Method::Prompt | acp::Method::Update),
        "no turn holds {line}"
    );
    same_as_theirs(method, line);
    message
}

/// Plays `input` through the reader that has a harness's ACP server replay
/// its sessions. The words on the first line say how it is set up. The rest
/// is what the server writes, in pieces of varying length. If it has a line
/// of `---`, what comes before that is what it writes before the run, whose
/// sessions the replay then leaves out. However it is cut, the same messages
/// come out. Returns how many do, and whether something was left out.
fn replay_input(input: &str) -> (usize, bool) {
    use guest::replay::{Options, Replayer, Snapshot};
    let (words, output) = input.split_once('\n').unwrap_or((input, ""));
    let says = |word| words.split(' ').any(|said| said == word);
    let options = Options {
        cwd: "/w".to_owned(),
        auth_method: says("auth").then(|| "key".to_owned()),
        read_model: says("model"),
        resume: says("resume"),
        target_session: says("target").then(|| "s".to_owned()),
        preserve_files: Vec::new(),
    };
    // Feeds `output` in pieces of at most `longest` bytes, for as long as the
    // guest would read on.
    let feed = |reader: &mut Replayer, output: &str, longest, messages: &mut Vec<_>| {
        let mut random = Random::new(output.len() as u64);
        let mut rest = output.as_bytes();
        while !rest.is_empty() && !reader.is_finished() {
            let (piece, more) = rest.split_at(rest.len().min(1 + random.below(longest)));
            reader.feed(piece, &mut |message| {
                messages.push(message);
                true
            });
            rest = more;
        }
    };
    let (snapshot, output) = match output.split_once("\n---\n") {
        None => (Snapshot::empty(), output),
        Some((before, output)) => {
            let options = Options {
                read_model: false,
                ..options.clone()
            };
            let (mut reader, _) = Replayer::new_snapshot(options);
            let mut messages = Vec::new();
            feed(&mut reader, &format!("{before}\n"), 64, &mut messages);
            assert!(messages.is_empty(), "from before the run in {input:?}");
            match reader.into_snapshot() {
                Some(snapshot) => (snapshot, output),
                // The guest then replays nothing.
                None => return (0, true),
            }
        }
    };
    let replay = |longest| {
        let (mut reader, _) = Replayer::new_replay(options.clone(), snapshot.clone());
        let mut messages = Vec::new();
        feed(&mut reader, output, longest, &mut messages);
        let outcome = reader.finish(&mut |message| {
            messages.push(message);
            true
        });
        (outcome, messages)
    };
    let replayed = replay(64);
    // The guest reads at most 64 KiB at once.
    for longest in [1, 64 << 10] {
        assert_eq!(replayed, replay(longest), "in pieces of {input:?}");
    }
    let (outcome, messages) = replayed;
    read_turns(&messages, input);
    (messages.len(), outcome.left_out)
}

/// The most bytes that the transcript of the `run-transcript` target holds.
const TRANSCRIPT: u64 = 4096;

/// The file that a run's transcript is written to.
#[derive(Clone, Default)]
struct Kept(Arc<Mutex<Vec<u8>>>);

impl Write for Kept {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Feeds the lines of `input` to a run's transcript, first as a session's,
/// where one that starts with `>` comes from the client, and `>!` stops the
/// run, and then each as one that the guest read in a harness's file. Once
/// the transcript is full, nothing more is written. Returns, for each, how
/// many messages it holds, and whether it is full.
fn run_transcript_input(input: &str) -> [(usize, bool); 2] {
    [true, false].map(|is_session| {
        let kept = Kept::default();
        // How much it held once it was full.
        let full = Arc::new(OnceLock::new());
        let on_limit = {
            let (kept, full) = (kept.clone(), Arc::clone(&full));
            move || full.set(kept.0.lock().unwrap().len()).unwrap()
        };
        let mut transcript = ap::session::SessionTranscript::with_limit_and_clock(
            "k3x9q2mf".to_owned(),
            ("coder".to_owned(), control::Credential::Unkept),
            vec![work()],
            kept.clone(),
            TRANSCRIPT,
            on_limit,
            || "2026-12-22T12:00:00Z".to_owned(),
        );
        for line in input.split('\n') {
            let from_client = line.strip_prefix('>');
            match (is_session, from_client) {
                (true, Some("!")) => transcript.stop_received(),
                (true, Some(line)) => transcript.from_client(line.as_bytes()),
                (true, None) => transcript.from_guest(line.as_bytes(), Some("opus")),
                (false, _) => transcript.from_file(from_client.unwrap_or(line).as_bytes()),
            }
        }
        if is_session {
            transcript.end("it stopped", Some("opus"));
        }
        let written = kept.0.lock().unwrap();
        let length = written.len();
        assert!(length as u64 <= TRANSCRIPT, "{length} bytes of {input:?}");
        assert!(
            full.get().is_none_or(|full| *full == length),
            "written past the limit in {input:?}"
        );
        (transcript_lines(&written), full.get().is_some())
    })
}

/// Checks that `written`, a transcript of the run `k3x9q2mf`, holds one
/// message of a turn on each line, which `acp::read` takes only up to 4 MiB,
/// and that none names another session, or a file outside the share, or can
/// drive a terminal. Returns how many it holds.
fn transcript_lines(written: &[u8]) -> usize {
    let written = std::str::from_utf8(written).unwrap();
    assert!(written.is_empty() || written.ends_with('\n'), "{written:?}");
    for line in written.split_terminator('\n') {
        assert!(
            !(line.chars()).any(|c| c.is_control() || agentfile::changes_direction(c)),
            "{line:?} can drive a terminal"
        );
        let session = match turn_message(line) {
            acp::Message::Request {
                request: acp::Request::Prompt { session_id, .. },
                ..
            } => session_id,
            acp::Message::Notification(acp::Notification::Update { session_id, update }) => {
                update_on_host(&update, line);
                session_id
            }
            _ => continue,
        };
        assert_eq!(session, "k3x9q2mf", "another session in {line}");
    }
    written.lines().count()
}

const DEVICE_MEMORY: usize = 1 << 16;
const DEVICE_QUEUES: usize = 2;
const DEVICE_QUEUE_SIZE: u16 = 32;

fn number(word: Option<&str>) -> Option<u64> {
    let word = word?;
    match word.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => word.parse().ok(),
    }
}

/// What a line of a guest's input does to a device. A line that pokes guest
/// memory does so itself.
enum Poke<'a> {
    /// Writes these bytes to the register at this offset.
    Set(u64, &'a [u8]),
    /// Reads the register at this offset into these bytes.
    Get(u64, &'a mut [u8]),
    /// Makes the device drain its queues.
    Run,
}

/// Plays a guest: each line pokes guest memory or a device register, and
/// `run` makes the device drain its queues. Text lets the generator's edits
/// reach deep into a valid setup. `device` gets each poke at a register, in
/// order with the guest's writes to memory.
fn play(input: &str, memory: &GuestMemory, mut device: impl FnMut(Poke)) {
    for line in input.lines() {
        let mut words = line.split_whitespace();
        let verb = words.next();
        let (first, second, third) = (
            number(words.next()),
            number(words.next()),
            number(words.next()),
        );
        let width = |width: u64| (width as usize).min(8);
        match (verb, first, second, third) {
            (Some("mem"), Some(address), Some(value), _) => {
                let _ = memory.write(address, &value.to_le_bytes());
            }
            (Some("set"), Some(offset), Some(value), Some(bytes)) => {
                device(Poke::Set(offset, &value.to_le_bytes()[..width(bytes)]));
            }
            (Some("get"), Some(offset), Some(bytes), _) => {
                device(Poke::Get(offset, &mut [0; 8][..width(bytes)]));
            }
            (Some("run"), ..) => device(Poke::Run),
            _ => {}
        }
    }
}

/// Plays a guest against the transport alone. Returns how many chains the
/// device accepted.
fn device_input(input: &str) -> usize {
    let memory = GuestMemory::new(DEVICE_MEMORY).expect("guest memory");
    let mut device = Transport::new(19, 1, vec![3; 8], DEVICE_QUEUES, DEVICE_QUEUE_SIZE);
    let mut accepted = 0;
    play(input, &memory, |poke| match poke {
        Poke::Set(offset, bytes) => {
            let _ = device.write(offset, bytes);
        }
        Poke::Get(offset, bytes) => device.read(offset, bytes),
        Poke::Run => accepted += drain(&mut device, &memory),
    });
    accepted
}

/// Reads the payload of a computer-use request, one byte for each
/// character of `input`, as the host reads it, and checks the events that
/// the host would send for it, and for `input` as key names and as text.
/// A request the reader takes is one the writer writes the same way. The
/// guest reads `input` as the payload of each answer that carries none, and
/// takes it only when it is empty. Returns whether the host would carry it
/// out.
fn computer_input(input: &str) -> bool {
    for answer in [ToGuest::Done, ToGuest::Unsettled, ToGuest::NoKey] {
        let mut tagged = Vec::new();
        answer.write(&mut tagged).unwrap();
        let mut wire = u32::try_from(input.len() + 1)
            .unwrap()
            .to_le_bytes()
            .to_vec();
        wire.push(tagged[4]);
        wire.extend_from_slice(input.as_bytes());
        match ToGuest::read(&mut wire.as_slice()) {
            Ok(Some(read)) if input.is_empty() => assert_eq!(read, answer),
            Err(ProtocolError::Malformed) if !input.is_empty() => {}
            read => panic!("{input:?} read as {read:?}"),
        }
    }
    let mut tagged = Vec::new();
    ToHost::Computer(Computer::Screenshot)
        .write(&mut tagged)
        .unwrap();
    let mut body = vec![tagged[4]];
    body.extend(input.chars().map(|c| c as u32 as u8));
    let mut wire = u32::try_from(body.len()).unwrap().to_le_bytes().to_vec();
    wire.extend(&body);
    for request in [
        Computer::Key(input.to_owned()),
        Computer::Type(input.to_owned()),
    ] {
        same_reports(&request);
    }
    match ToHost::read(&mut wire.as_slice()) {
        Ok(Some(ToHost::Computer(request))) => {
            let mut again = Vec::new();
            ToHost::Computer(request.clone()).write(&mut again).unwrap();
            assert_eq!(again, wire, "{request:?}");
            same_reports(&request)
        }
        Ok(other) => panic!("{input:?} read as {other:?}"),
        Err(_) => false,
    }
}

/// Reads `input`, one byte for each character, as the body of what the init
/// asks the compositor, which it takes only as the writer writes it, and as
/// the frames the compositor answers each request with, which the built-in server
/// takes only within its bounds. A list the server takes reaches the model
/// as a JSON array of as many windows, each with the values it read.
/// Returns whether the compositor reads a request, and whether the server
/// takes a list, a capture, a change to a window, a launch's window, and a
/// UI tree. It takes an act on an element, and a text typed, just as it
/// takes a change.
fn compositor_input(input: &str) -> (bool, bool, bool, bool, bool, bool) {
    let bytes: Vec<u8> = input.chars().map(|c| c as u32 as u8).collect();
    let mut framed = u32::try_from(bytes.len()).unwrap().to_le_bytes().to_vec();
    framed.extend(&bytes);
    let request = match ToCompositor::read(&mut framed.as_slice()) {
        Ok(Some(request)) => {
            let mut again = Vec::new();
            request.write(&mut again).unwrap();
            assert_eq!(again, framed, "{request:?}");
            true
        }
        Ok(None) => panic!("{input:?} read as nothing"),
        Err(_) => false,
    };
    let listed = match guest::mcp::compositor_answer(&mut bytes.as_slice(), &ToCompositor::Windows)
    {
        Ok(Carried::Windows(windows)) => {
            assert!(windows.len() <= guest::mcp::MAX_WINDOWS);
            for window in &windows {
                FromCompositor::Window(window.clone())
                    .write(&mut Vec::new())
                    .unwrap_or_else(|error| panic!("{window:?}: {error:?}"));
            }
            same_windows(&windows);
            true
        }
        Ok(other) => panic!("{input:?} read as {other:?}"),
        Err(_) => false,
    };
    let captured =
        match guest::mcp::compositor_answer(&mut bytes.as_slice(), &ToCompositor::Capture(1)) {
            Ok(Carried::Png(png)) => {
                assert!(!png.is_empty() && png.len() <= guest::mcp::MAX_PNG);
                true
            }
            Ok(other) => panic!("{input:?} read as {other:?}"),
            Err(_) => false,
        };
    let changed =
        match guest::mcp::compositor_answer(&mut bytes.as_slice(), &ToCompositor::Focus(1)) {
            Ok(Carried::Settled | Carried::Unsettled) => true,
            Ok(other) => panic!("{input:?} read as {other:?}"),
            Err(_) => false,
        };
    let launched =
        match guest::mcp::compositor_answer(&mut bytes.as_slice(), &ToCompositor::Launched(1)) {
            Ok(Carried::Opened { .. }) => true,
            Ok(other) => panic!("{input:?} read as {other:?}"),
            Err(_) => false,
        };
    let tree = match guest::mcp::compositor_answer(&mut bytes.as_slice(), &ToCompositor::UiTree(1))
    {
        Ok(Carried::Tree(tree)) => {
            assert!(!tree.is_empty() && tree.len() <= guest::mcp::MAX_TREE);
            true
        }
        Ok(other) => panic!("{input:?} read as {other:?}"),
        Err(_) => false,
    };
    let act = ToCompositor::UiAct {
        window: 1,
        element: "/a/1".to_owned(),
        action: "press".to_owned(),
    };
    for request in [act, ToCompositor::Type(String::new())] {
        let took = match guest::mcp::compositor_answer(&mut bytes.as_slice(), &request) {
            Ok(Carried::Settled | Carried::Unsettled) => true,
            Ok(other) => panic!("{input:?} read as {other:?}"),
            Err(_) => false,
        };
        assert_eq!(took, changed, "{request:?}: {input:?}");
    }
    (request, listed, captured, changed, launched, tree)
}

/// Reads `input`, each character as a byte, as the payload of a call from
/// the guest, as the host does. A call it reads is written back as the same
/// bytes. Returns whether it read a call.
fn call_input(input: &str) -> bool {
    let mut tagged = Vec::new();
    ToHost::Call(Call::List).write(&mut tagged).unwrap();
    let mut body = vec![tagged[4]];
    body.extend(input.chars().map(|c| c as u32 as u8));
    let mut wire = u32::try_from(body.len()).unwrap().to_le_bytes().to_vec();
    wire.extend(&body);
    match ToHost::read(&mut wire.as_slice()) {
        Ok(Some(ToHost::Call(call))) => {
            let mut again = Vec::new();
            ToHost::Call(call.clone()).write(&mut again).unwrap();
            assert_eq!(again, wire, "{call:?}");
            true
        }
        Ok(other) => panic!("{input:?} read as {other:?}"),
        Err(_) => false,
    }
}

/// Feeds `input` to the lockfile reader, and checks that any lockfile it
/// accepts prints back to the same lock without panicking.
fn lock_input(input: &str) -> bool {
    let Ok(lock) = ap::lock::Lock::read(input) else {
        return false;
    };
    let printed = lock.text();
    let again = ap::lock::Lock::read(&printed)
        .unwrap_or_else(|error| panic!("printed lockfile failed to parse: {error:?}\n{printed:?}"));
    assert_eq!(again, lock, "printed lockfile differed:\n{printed:?}");
    true
}

/// Feeds `input` to `ToHost::Model`'s wire reader and to `ModelRecorder`,
/// checking round-tripping and that any shown stderr line holds no raw control
/// or bidi character and stays on one line.
fn model_report_input(input: &str) -> bool {
    let bytes = input.as_bytes();
    let mut wire = Vec::new();
    match ToHost::Model(bytes.to_vec()).write(&mut wire) {
        Ok(()) => {
            assert_eq!(
                ToHost::read(&mut wire.as_slice()).unwrap(),
                Some(ToHost::Model(bytes.to_vec())),
                "{input:?}"
            );
        }
        Err(ProtocolError::TooLarge(_)) => assert!(bytes.len() + 1 > MAX_BODY, "{input:?}"),
        Err(error) => panic!("unexpected ToHost::Model write error {error:?} for {input:?}"),
    }
    let mut recorder = ap::session::ModelRecorder::new(
        "fuzz-1".to_owned(),
        Path::new(""),
        None,
        agentfile::Harness::Claude,
        Some("opus".to_owned()),
    );
    let valid = ap::lock::is_valid_model(input);
    let line = recorder.report(bytes);
    if valid {
        assert_eq!(line, None, "{input:?}");
    } else {
        let line = line.unwrap_or_else(|| panic!("invalid model produced no message: {input:?}"));
        assert!(
            !line.chars().any(|c| {
                c.is_control() || (c.is_whitespace() && c != ' ') || agentfile::changes_direction(c)
            }),
            "unescaped control, whitespace, or bidi char leaked into stderr line: {line:?}"
        );
    }
    assert_eq!(recorder.report(b"claude-opus-5-5"), None);
    valid
}

/// Lists `windows` through the built-in server, and reads its answer with
/// serde_json.
fn same_windows(windows: &[guest::protocol::Window]) {
    let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"windows"}}"#;
    let mut connection = McpConnection {
        sent: std::io::Cursor::new(
            format!(
                "POST /mcp HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes(),
        ),
        answered: Vec::new(),
    };
    let offered = Offered {
        computer: true,
        agents: false,
    };
    let host = |_: &Tool, _: Client| Ok(Carried::Windows(windows.to_vec()));
    guest::mcp::serve(&mut connection, None, &Calls::default(), offered, &host);
    let answered = String::from_utf8(connection.answered).unwrap();
    let (_, body) = answered.split_once("\r\n\r\n").unwrap();
    let message: serde_json::Value = serde_json::from_str(body).unwrap();
    let text = message["result"]["content"][0]["text"].as_str().unwrap();
    let listed: serde_json::Value = serde_json::from_str(text).unwrap();
    let listed = listed.as_array().unwrap();
    assert_eq!(listed.len(), windows.len());
    for (listed, window) in listed.iter().zip(windows) {
        assert_eq!(listed["id"], window.id);
        assert_eq!(listed["title"], window.title.as_str());
        assert_eq!(listed["app_id"], window.app_id.as_str());
        assert_eq!(listed["x"], window.x);
        assert_eq!(listed["y"], window.y);
        assert_eq!(listed["width"], window.width);
        assert_eq!(listed["height"], window.height);
        assert_eq!(listed["focused"], window.focused);
    }
}

/// A connection to the built-in MCP server, whose client sends `sent`.
struct McpConnection {
    sent: std::io::Cursor<Vec<u8>>,
    answered: Vec<u8>,
}

impl std::io::Read for McpConnection {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.sent.read(buffer)
    }
}

impl Write for McpConnection {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.answered.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What a target's host makes of `tool`.
fn carried_out(tool: &Tool) -> Result<Carried, String> {
    match tool {
        Tool::Host(Computer::Screenshot) | Tool::Compositor(ToCompositor::Capture(_)) => {
            Ok(Carried::Png(b"\x89PNG".to_vec()))
        }
        Tool::Host(Computer::Type(_)) => Ok(Carried::Unsettled),
        // A refusal, which stops a batch.
        Tool::Host(Computer::PointerMove(at)) if at.x >= 1280 => Err("off the screen".into()),
        Tool::Compositor(ToCompositor::Windows) => Ok(Carried::Windows(Vec::new())),
        Tool::Compositor(ToCompositor::UiTree(_)) => Ok(Carried::Tree("{}".to_owned())),
        Tool::Host(_) | Tool::Compositor(_) => Ok(Carried::Settled),
        Tool::Launch(_) => Ok(Carried::Opened {
            window: 1,
            settled: true,
        }),
        Tool::Call(Call::List) => Ok(Carried::Agents(vec!["b".to_owned(), "a".to_owned()])),
        Tool::Call(Call::Stop { .. }) => Ok(Carried::Stopped),
        Tool::Call(_) => Ok(Carried::Turn {
            run: "r".to_owned(),
            stop: None,
            text: "\"\u{0}é".to_owned(),
        }),
    }
}

/// Checks that the protocol can carry `tool`, which a server asks for.
fn carriable(tool: &Tool) {
    let written = match tool {
        Tool::Host(request) => ToHost::Computer(request.clone()).write(&mut Vec::new()),
        Tool::Compositor(request) => request.write(&mut Vec::new()),
        // What a program's arguments can carry.
        Tool::Launch(command) => {
            match (command.iter()).all(|arg| arg.len() <= MAX_TEXT && !arg.contains('\0')) {
                true if !command.is_empty() => Ok(()),
                _ => Err(ProtocolError::Malformed),
            }
        }
        Tool::Call(call) => ToHost::Call(call.clone()).write(&mut Vec::new()),
    };
    written.unwrap_or_else(|error| panic!("{tool:?}: {error:?}"));
}

/// Serves `input` as what a program in the guest sends the built-in MCP
/// server. httparse reads every answer whole, with the body its length
/// gives, serde_json reads every JSON body as a JSON-RPC 2.0 message, and
/// nothing follows an answer that closes the connection. Every request the
/// server asks the host for, the protocol can carry. Returns whether a
/// request got a result.
fn server_input(input: &str) -> bool {
    let mut connection = McpConnection {
        sent: std::io::Cursor::new(input.as_bytes().to_vec()),
        answered: Vec::new(),
    };
    let offered = Offered {
        computer: true,
        agents: true,
    };
    let host = |tool: &Tool, _: Client| {
        carriable(tool);
        carried_out(tool)
    };
    guest::mcp::serve(&mut connection, None, &Calls::default(), offered, &host);
    let mut answered = &connection.answered[..];
    let mut results = false;
    while !answered.is_empty() {
        let mut fields = [httparse::EMPTY_HEADER; 16];
        let mut response = httparse::Response::new(&mut fields);
        let taken = match response.parse(answered) {
            Ok(httparse::Status::Complete(taken)) => taken,
            other => panic!("{input:?} was answered {answered:?}: {other:?}"),
        };
        let field = |name: &str| {
            (response.headers.iter())
                .find(|field| field.name.eq_ignore_ascii_case(name))
                .map(|field| String::from_utf8_lossy(field.value).into_owned())
        };
        let length: usize = field("content-length").unwrap().parse().unwrap();
        let body = &answered[taken..taken + length];
        answered = &answered[taken + length..];
        if field("connection").as_deref() == Some("close") {
            assert!(answered.is_empty(), "{input:?}: an answer after a close");
        }
        if field("content-type").as_deref() == Some("application/json") {
            let message: serde_json::Value = serde_json::from_slice(body)
                .unwrap_or_else(|error| panic!("{input:?}: {error}: {body:?}"));
            assert_eq!(message["jsonrpc"], "2.0", "{message}");
            results |= message.get("result").is_some();
        }
    }
    results
}

const RUN: usize = 32 * 1024;
/// The most bytes that [`wire`] makes, past the limits that the targets reach.
const MAX_WIRE: usize = 20 << 20;

/// The bytes that `input` stands for: one for each character up to U+00FF,
/// a run of spaces for each [`run`], and the UTF-8 of any other.
fn wire(input: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    for character in input.chars() {
        match u8::try_from(character) {
            Ok(byte) => bytes.push(byte),
            Err(_) if run!().contains(character) => bytes.resize(bytes.len() + RUN, b' '),
            Err(_) => bytes.extend(character.encode_utf8(&mut [0; 4]).as_bytes()),
        }
        if bytes.len() >= MAX_WIRE {
            break;
        }
    }
    bytes
}

/// Bytes that come in pieces of 1 byte to 8 KiB, as they do from a pipe.
struct Pieces<'a>(&'a [u8]);

impl<'a> Pieces<'a> {
    /// The next piece, which is empty once there are no more.
    fn piece(&self) -> &'a [u8] {
        let mixed = self.0.len() + usize::from(self.0.first().copied().unwrap_or_default());
        &self.0[..self.0.len().min(1 << (mixed % 14))]
    }
}

impl Read for Pieces<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.piece().read(buffer)?;
        self.consume(read);
        Ok(read)
    }
}

impl BufRead for Pieces<'_> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        Ok(self.piece())
    }

    fn consume(&mut self, amount: usize) {
        self.0 = &self.0[amount..];
    }
}

/// How long a slow tool waits at most: a guard against a hang, once the
/// thread that reads what the app sends has panicked.
const SLOW: Duration = Duration::from_secs(300);

/// The other ends of the connections that slow tools wait on, until the app
/// has sent all that it sends.
type Waiting = Mutex<Option<Vec<UnixStream>>>;

/// What an app sends, whose end ends each slow tool.
struct AppSends<'a>(Pieces<'a>, &'a Waiting);

impl Read for AppSends<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.fill_buf()?.read(buffer)?;
        self.consume(read);
        Ok(read)
    }
}

impl BufRead for AppSends<'_> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        let piece = self.0.piece();
        if piece.is_empty() {
            *self.1.lock().unwrap() = None;
        }
        Ok(piece)
    }

    fn consume(&mut self, amount: usize) {
        self.0.consume(amount);
    }
}

/// Holds up `call`, until the app cancels it or has sent all that it sends.
fn hold_up(call: &ap::app::Call, waiting: &Waiting) {
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    ours.set_read_timeout(Some(SLOW)).unwrap();
    if !call.waits_for(&ours).unwrap() {
        return;
    }
    let end = theirs.as_raw_fd();
    match waiting.lock().unwrap().as_mut() {
        Some(waiting) => waiting.push(theirs),
        None => return,
    }
    let _ = ours.read(&mut [0]);
    // A cancelled call leaves no file open.
    if let Some(waiting) = waiting.lock().unwrap().as_mut() {
        waiting.retain(|theirs| theirs.as_raw_fd() != end);
    }
}

/// Serves `input`, as [`wire`] reads it, as what an app sends `ap mcp`. Each
/// answer is one line that serde_json reads as a JSON-RPC 2.0 response. Each
/// request, and each line that is no message, gets one answer, but for a
/// request that the app cancels, which gets one at most, and nothing else
/// gets any. No tool that calls an agent is asked for. A launch is slow, so
/// that calls pile up, and the app cancels some that are under way. Returns
/// how many results and how many errors the app got.
fn app_input(input: &str) -> (usize, usize) {
    let sent = wire(input);
    let waiting = Mutex::new(Some(Vec::new()));
    let mut answered = Vec::new();
    ap::app::serve(
        AppSends(Pieces(&sent), &waiting),
        &mut answered,
        &|call, tool| {
            assert!(!matches!(tool, Tool::Call(_)), "an app called an agent");
            carriable(tool);
            if let Tool::Launch(_) = tool {
                hold_up(call, &waiting);
            }
            carried_out(tool)
        },
        |error| panic!("an app that reads everything is gone: {error}"),
    );
    let (mut results, mut errors) = (0, 0);
    let mut answers = BTreeMap::new();
    for line in lines(&answered) {
        let message: serde_json::Value =
            serde_json::from_slice(line).unwrap_or_else(|error| panic!("{error}: {line:?}"));
        assert_eq!(message["jsonrpc"], "2.0", "{message}");
        match (message.get("result"), message.get("error")) {
            (Some(_), None) => results += 1,
            (None, Some(_)) => errors += 1,
            _ => panic!("{message} is no response"),
        }
        let id = match &message["id"] {
            serde_json::Value::String(id) => acp::Id::String(id.clone()),
            serde_json::Value::Number(id) => acp::Id::Number(id.as_i64().unwrap()),
            id => {
                assert!(id.is_null() && message.get("id").is_some(), "{message}");
                acp::Id::Null
            }
        };
        *answers.entry(format!("{id:?}")).or_insert(0) += 1;
    }
    assert!(answered.is_empty() || answered.ends_with(b"\n"));
    let (mut owed, mut cancelled) = (BTreeMap::new(), BTreeSet::new());
    for line in lines(&sent) {
        match app_line(line) {
            AppLine::Owed(id) => *owed.entry(format!("{id:?}")).or_insert(0) += 1,
            AppLine::Cancels(id) => {
                cancelled.insert(format!("{id:?}"));
            }
            AppLine::Quiet => {}
        }
    }
    for (id, count) in &answers {
        assert!(Some(count) <= owed.get(id), "{id} got {count} answers");
    }
    for (id, count) in &owed {
        assert!(
            answers.get(id) == Some(count) || cancelled.contains(id),
            "{id} got {:?} of {count} answers",
            answers.get(id)
        );
    }
    (results, errors)
}

/// The lines of `bytes`, the last of which may lack its line feed.
fn lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split_inclusive(|byte| *byte == b'\n')
        .map(|line| line.strip_suffix(b"\n").unwrap_or(line))
}

/// What a line from an app is to `ap mcp`.
enum AppLine {
    /// It gets one answer, with this ID.
    Owed(acp::Id),
    /// It cancels the request with this ID.
    Cancels(acp::Id),
    Quiet,
}

/// Reads `line` as MCP says: an ID is never null, and only a request, or
/// what is no message, gets an answer.
fn app_line(line: &[u8]) -> AppLine {
    use acp::{Envelope, Id, Value};
    let message = (line.len() <= acp::MAX_MESSAGE)
        .then(|| std::str::from_utf8(line).ok())
        .flatten()
        .and_then(extensions::json::parse);
    match message.map(Envelope::read) {
        Some(Ok(Envelope::Request { id, .. })) => AppLine::Owed(id),
        Some(Ok(Envelope::Notification { method, params })) => {
            let named = (params.as_ref()).and_then(|params| params.get("requestId"));
            match named {
                Some(Value::String(id)) if method == "notifications/cancelled" => {
                    AppLine::Cancels(Id::String(id.clone()))
                }
                Some(Value::Number(id)) if method == "notifications/cancelled" => id
                    .parse()
                    .map_or(AppLine::Quiet, |id| AppLine::Cancels(Id::Number(id))),
                _ => AppLine::Quiet,
            }
        }
        Some(Ok(Envelope::Response { id, .. })) if id != Id::Null => AppLine::Quiet,
        _ => AppLine::Owed(Id::Null),
    }
}

/// The most that the host may hold while it reads what a guest answers a
/// tool with: twice the longest answer, because a vector that grows can
/// double, and 2 MiB for the message that it reads. An input can hold more.
const MAX_HELD: usize = 2 * guest::mcp::MAX_PNG + (2 << 20);
const _: () = assert!(MAX_HELD < MAX_WIRE);

/// Reads `input`, as [`wire`] reads it, as what a guest answers an app's
/// tool with, which comes as the output of the run, in pieces of varying
/// length. The host takes only what the tool asks for, within its limits,
/// and holds no more than [`MAX_HELD`] meanwhile. Then reads it as all that
/// comes from the run, whose messages the guest doesn't choose, so only the
/// limits on what is taken hold. Returns whether either way takes a capture,
/// a list of windows, a UI tree, a launch's window, and a change.
fn answer_input(input: &str) -> [bool; 5] {
    let bytes = wire(input);
    let mut output = Vec::new();
    let mut rest = Pieces(&bytes);
    while !rest.piece().is_empty() {
        let piece = rest.piece();
        ap::runs::send_to_exec(&mut output, &FromRun::Stdout(piece.to_vec())).unwrap();
        rest.consume(piece.len());
    }
    ap::runs::send_to_exec(&mut output, &FromRun::End(End::Exited(0))).unwrap();
    [
        Tool::Compositor(ToCompositor::Capture(1)),
        Tool::Compositor(ToCompositor::Windows),
        Tool::Compositor(ToCompositor::UiTree(1)),
        Tool::Launch(vec!["x".to_owned()]),
        Tool::Host(Computer::Key("a".to_owned())),
    ]
    .map(|tool| {
        let takes = |stream: &[u8]| {
            let answer = ap::app::read_answer(Pieces(stream), &tool);
            match (&tool, answer) {
                (_, Err(_)) => return false,
                (Tool::Compositor(ToCompositor::Capture(_)), Ok(Carried::Png(png))) => {
                    assert!(!png.is_empty() && png.len() <= guest::mcp::MAX_PNG);
                }
                (Tool::Compositor(ToCompositor::Windows), Ok(Carried::Windows(windows))) => {
                    assert!(windows.len() <= guest::mcp::MAX_WINDOWS);
                }
                (Tool::Compositor(ToCompositor::UiTree(_)), Ok(Carried::Tree(tree))) => {
                    assert!(!tree.is_empty() && tree.len() <= guest::mcp::MAX_TREE);
                }
                (Tool::Launch(_), Ok(Carried::Opened { .. }))
                | (Tool::Host(_), Ok(Carried::Settled | Carried::Unsettled)) => {}
                (_, Ok(other)) => panic!("{tool:?} got {other:?}"),
            }
            true
        };
        let (took, held) = counting_alloc::peak(|| takes(&output));
        assert!(held <= MAX_HELD, "{tool:?} held {held} bytes");
        takes(&bytes) || took
    })
}

/// Whether the host carries out `request`. Every report it would send fits
/// its device, names a point on the screen, and a key or a button the
/// device has, and leaves no key or button held.
fn same_reports(request: &Computer) -> bool {
    let Ok(reports) = ap::boot::computer_reports(request, &vmm::input::Layout::default()) else {
        return false;
    };
    let mut held = BTreeSet::new();
    for (kind, events) in &reports {
        assert!((1..=2).contains(&events.len()), "{request:?}");
        for event in events {
            match (kind, event.kind, event.code) {
                (Kind::Pointer, EV_ABS, ABS_X) => {
                    assert!((0..WIDTH as i32).contains(&event.value));
                }
                (Kind::Pointer, EV_ABS, ABS_Y) => {
                    assert!((0..HEIGHT as i32).contains(&event.value));
                }
                (Kind::Pointer, EV_REL, REL_WHEEL | REL_HWHEEL) => assert_ne!(event.value, 0),
                (Kind::Pointer, EV_KEY, BTN_LEFT | BTN_MIDDLE | BTN_RIGHT)
                | (Kind::Keyboard, EV_KEY, 1..=248) => {
                    let changed = match event.value {
                        1 => held.insert((*kind == Kind::Pointer, event.code)),
                        0 => held.remove(&(*kind == Kind::Pointer, event.code)),
                        _ => false,
                    };
                    assert!(changed, "{request:?} sent {event:?}");
                }
                _ => panic!("{request:?} sent {event:?} to the {kind:?}"),
            }
        }
    }
    assert!(held.is_empty(), "{request:?} leaves {held:?} held");
    true
}

/// Encodes an image as a PNG, with our encoder, and decodes it with png's:
/// the first two characters of `input` give its width and height, less
/// one, and the rest its pixels, one byte for each character. Returns
/// whether `input` held every pixel.
fn png_input(input: &str) -> bool {
    let bytes: Vec<u8> = input.chars().map(|c| c as u32 as u8).collect();
    let (width, height, rgb) = match bytes[..] {
        [width, height, ref rgb @ ..] => (u32::from(width) + 1, u32::from(height) + 1, rgb),
        _ => (1, 1, &bytes[..]),
    };
    let encoded = vmm::gpu::png(rgb, width, height);
    let mut reader = png::Decoder::new(std::io::Cursor::new(encoded))
        .read_info()
        .expect("png reads the header");
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).expect("png reads the image");
    assert_eq!((info.width, info.height), (width, height));
    assert_eq!(
        (info.color_type, info.bit_depth),
        (png::ColorType::Rgb, png::BitDepth::Eight)
    );
    let size = (width * height * 3) as usize;
    let mut expected = rgb[..size.min(rgb.len())].to_vec();
    expected.resize(size, 0);
    assert_eq!(&pixels[..info.buffer_size()], expected);
    rgb.len() >= size
}

/// Decodes one AV1 temporal unit with `nanocodec::av1::Decoder` and asserts
/// that every visible Y, U, and V sample matches `recon` bit-for-bit.
fn assert_av1_matches_nanocodec(
    dec: &mut nanocodec::av1::Decoder,
    bitstream: &[u8],
    recon: &av1::Frame,
    frame_idx: usize,
) {
    let pic = dec
        .decode(bitstream)
        .unwrap_or_else(|e| panic!("nanocodec failed to decode frame {frame_idx}: {e:?}"));
    let y_view = pic.plane(nanocodec::PlaneIndex::Y).view();
    for r in 0..recon.height() {
        assert_eq!(
            &y_view.row(r)[..recon.width()],
            recon.y_row(r),
            "nanocodec Y row {r} mismatch on frame {frame_idx}"
        );
    }
    let u_view = pic.plane(nanocodec::PlaneIndex::U).view();
    for r in 0..recon.height() / 2 {
        assert_eq!(
            &u_view.row(r)[..recon.width() / 2],
            recon.u_row(r),
            "nanocodec U row {r} mismatch on frame {frame_idx}"
        );
    }
    let v_view = pic.plane(nanocodec::PlaneIndex::V).view();
    for r in 0..recon.height() / 2 {
        assert_eq!(
            &v_view.row(r)[..recon.width() / 2],
            recon.v_row(r),
            "nanocodec V row {r} mismatch on frame {frame_idx}"
        );
    }
}

/// Encodes a sequence of arbitrary pixel buffers and superblock dirty masks
/// with `crates/av1`, writes the stream with `av1::WebmWriter`, and checks
/// that `crates/av1` never panics and that every frame decodes
/// bit-identically to the encoder's internal `LAST_FRAME` reconstruction in
/// `nanocodec`. Returns how many frames were encoded and verified.
fn av1_input(input: &str) -> usize {
    let bytes: Vec<u8> = input.chars().map(|c| c as u32 as u8).collect();

    // Any size is refused or accepted, never a panic.
    if bytes.len() >= 2 {
        let _ = av1::Config {
            width: u32::from(bytes[0]) * 17,
            height: u32::from(bytes[1]) * 17,
            base_q_idx: 0,
        }
        .validate();
    }

    let flags = bytes.first().copied().unwrap_or(0);
    let use_i420 = (flags & 0x01) != 0;
    let lossless = (flags & 0x04) != 0;
    // Periodically exercise a >64-superblock frame (514x450 = 9x8 = 72 SBs ->
    // 2 dirty-mask u64 words) while keeping most inputs small and fast.
    let (width, height) = if (flags & 0x0E) == 0x0E {
        (514u32, 450u32)
    } else {
        let w = 2 * (u32::from(bytes.get(1).copied().unwrap_or(31) % 96) + 1);
        let h = 2 * (u32::from(bytes.get(2).copied().unwrap_or(31) % 96) + 1);
        (w, h)
    };
    let base_q_idx = if lossless {
        0
    } else {
        bytes.get(3).copied().unwrap_or(av1::DEFAULT_BASE_Q_IDX)
    };
    let num_frames = 1 + usize::from(bytes.get(4).copied().unwrap_or(2) % 4);

    let config = av1::Config {
        width,
        height,
        base_q_idx,
    };
    let mut enc = av1::Encoder::new(config).expect("valid fuzz AV1 config");
    let mut dec = nanocodec::av1::Decoder::new();
    let mut webm =
        av1::WebmWriter::new(std::io::Cursor::new(Vec::new()), &enc).expect("WebmWriter");

    let w = width as usize;
    let h = height as usize;
    let mask_words = enc.dirty_mask_words();

    // Verify error paths on short buffers / missing reference before keyframe.
    let _ = enc.encode_inter_xrgb(&[], &[]);
    let _ = enc.encode_keyframe_xrgb(&bytes);

    let mut cursor = 5usize;
    let mut next_byte = || -> u8 {
        if bytes.is_empty() {
            0
        } else {
            let b = bytes[cursor % bytes.len()];
            cursor = cursor.wrapping_add(1);
            b
        }
    };

    let mut rng = 0x9E37_79B9_7F4A_7C15u64 ^ (bytes.len() as u64);
    for &b in bytes.iter().take(32) {
        rng = rng.rotate_left(7) ^ u64::from(b);
    }
    if rng == 0 {
        rng = 1;
    }
    let mut prng = || -> u64 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    let mut xrgb = vec![0u8; w * h * 4];
    let mut y_buf = vec![0u8; w * h];
    let mut u_buf = vec![128u8; (w / 2) * (h / 2)];
    let mut v_buf = vec![128u8; (w / 2) * (h / 2)];
    let mut ts_ms = 0u64;

    for frame_idx in 0..num_frames {
        let mode = next_byte();
        let is_key = frame_idx == 0 || (mode & 0x01) != 0;
        let pattern = (mode >> 1) & 0x03;

        // Build pixel buffer according to `pattern` to exercise flat, palette,
        // sharp-edge, and high-frequency noisy inputs.
        if use_i420 {
            let c0 = next_byte();
            let c1 = next_byte();
            let c2 = next_byte();
            match pattern {
                0 => {
                    // Two-to-three tone crisp blocks (exercises screen-content palette).
                    for r in 0..h {
                        for c in 0..w {
                            let sel = ((r / 4) ^ (c / 4) ^ frame_idx) % 3;
                            y_buf[r * w + c] = [c0, c1, c2][sel];
                        }
                    }
                    u_buf.fill(c1);
                    v_buf.fill(c2);
                }
                1 => {
                    // Raw fuzz bytes tiled across planes.
                    for (i, px) in y_buf.iter_mut().enumerate() {
                        *px = bytes
                            .get((i + frame_idx * 7) % bytes.len().max(1))
                            .copied()
                            .unwrap_or(c0);
                    }
                    for (i, px) in u_buf.iter_mut().enumerate() {
                        *px = (prng() as u8) ^ c1 ^ (i as u8);
                    }
                    for (i, px) in v_buf.iter_mut().enumerate() {
                        *px = (prng() as u8) ^ c2 ^ (i as u8);
                    }
                }
                2 => {
                    // Solid background with 1px lines and gradient.
                    for r in 0..h {
                        for c in 0..w {
                            y_buf[r * w + c] = if r == 0 || c == 0 || r == c {
                                c1
                            } else {
                                c0.wrapping_add((c as u8).wrapping_mul(3))
                            };
                        }
                    }
                    u_buf.fill(128);
                    v_buf.fill(128);
                }
                _ => {
                    // High-frequency PRNG noise.
                    for px in &mut y_buf {
                        *px = prng() as u8;
                    }
                    for px in &mut u_buf {
                        *px = prng() as u8;
                    }
                    for px in &mut v_buf {
                        *px = prng() as u8;
                    }
                }
            }
        } else {
            let pal = [
                (next_byte(), next_byte(), next_byte()),
                (next_byte(), next_byte(), next_byte()),
                (next_byte(), next_byte(), next_byte()),
                (next_byte(), next_byte(), next_byte()),
            ];
            match pattern {
                0 => {
                    // Crisp 4-color text/UI blocks (palette mode + sharp transitions).
                    for r in 0..h {
                        for c in 0..w {
                            let idx = ((r / 3) + (c / 2) * 3 + frame_idx) & 3;
                            let (red, g, b) = pal[idx];
                            let off = (r * w + c) * 4;
                            xrgb[off] = b;
                            xrgb[off + 1] = g;
                            xrgb[off + 2] = red;
                            xrgb[off + 3] = 0;
                        }
                    }
                }
                1 => {
                    // Tiled fuzz bytes.
                    let n = bytes.len();
                    if n == 0 {
                        xrgb.fill(pal[0].0);
                    } else {
                        for (i, slot) in xrgb.iter_mut().enumerate() {
                            *slot = bytes[(i + frame_idx * 13) % n];
                        }
                    }
                }
                2 => {
                    // Flat fill with deterministic horizontal/vertical stripes.
                    for r in 0..h {
                        for c in 0..w {
                            let (red, g, b) = if (r + frame_idx) % 11 == 0 || c % 13 == 0 {
                                pal[1]
                            } else {
                                pal[0]
                            };
                            let off = (r * w + c) * 4;
                            xrgb[off] = b;
                            xrgb[off + 1] = g;
                            xrgb[off + 2] = red;
                            xrgb[off + 3] = 0;
                        }
                    }
                }
                _ => {
                    // Arbitrary PRNG pixels.
                    for chunk in xrgb.as_chunks_mut::<4>().0 {
                        *chunk = (prng() as u32).to_le_bytes();
                    }
                }
            }
        }

        // Build an arbitrary superblock dirty mask (possibly with extra trailing words).
        let extra_words = usize::from((mode >> 3) & 0x01);
        let mut dirty_mask = vec![0u64; mask_words + extra_words];
        match (mode >> 4) & 0x03 {
            0 => {} // All clean (O(1) inter skip).
            1 => dirty_mask.fill(u64::MAX),
            2 => {
                // Directly from fuzz input bytes.
                for word in &mut dirty_mask {
                    let mut acc = 0u64;
                    for shift in 0..8 {
                        acc |= u64::from(next_byte()) << (shift * 8);
                    }
                    *word = acc;
                }
            }
            _ => {
                // Sparse single-bit or PRNG mask.
                for word in &mut dirty_mask {
                    *word = prng() & prng();
                }
            }
        }

        // Optional motion hints or settle-frame coding on inter frames so the
        // nightly fuzzer checks those paths against `nanocodec` too.
        let inter_kind = if is_key { 0 } else { (mode >> 6) & 0x03 };
        let hints = if inter_kind == 1 {
            let count = usize::from(next_byte() & 0x07);
            let mut list = Vec::with_capacity(count);
            for _ in 0..count {
                let x = u32::from(next_byte()) * 2;
                let y = u32::from(next_byte()) * 2;
                let w = u32::from(next_byte()) * 2;
                let h = u32::from(next_byte()) * 2;
                let dx = i32::from(next_byte() as i8);
                let dy = i32::from(next_byte() as i8);
                list.push(av1::MotionHint {
                    x,
                    y,
                    width: w,
                    height: h,
                    dx,
                    dy,
                });
            }
            list
        } else {
            Vec::new()
        };

        let bitstream = if use_i420 {
            let frame = av1::Frame::from_i420(width, height, &y_buf, &u_buf, &v_buf)
                .expect("valid fuzz I420 frame");
            if is_key {
                Some(enc.encode_keyframe(&frame).expect("encode_keyframe"))
            } else if inter_kind == 2 {
                let settle_q = next_byte() & 0x1F;
                enc.encode_settle(&frame, &dirty_mask, settle_q)
                    .expect("encode_settle")
            } else if inter_kind == 1 {
                Some(
                    enc.encode_inter_with_hints(&frame, &dirty_mask, &hints)
                        .expect("encode_inter_with_hints"),
                )
            } else {
                Some(enc.encode_inter(&frame, &dirty_mask).expect("encode_inter"))
            }
        } else if is_key {
            Some(
                enc.encode_keyframe_xrgb(&xrgb)
                    .expect("encode_keyframe_xrgb"),
            )
        } else if inter_kind == 2 {
            let settle_q = next_byte() & 0x1F;
            enc.encode_settle_xrgb(&xrgb, &dirty_mask, settle_q)
                .expect("encode_settle_xrgb")
        } else if inter_kind == 1 {
            Some(
                enc.encode_inter_xrgb_with_hints(&xrgb, &dirty_mask, &hints)
                    .expect("encode_inter_xrgb_with_hints"),
            )
        } else {
            Some(
                enc.encode_inter_xrgb(&xrgb, &dirty_mask)
                    .expect("encode_inter_xrgb"),
            )
        };

        let Some(bitstream) = bitstream else {
            continue;
        };

        assert_av1_matches_nanocodec(&mut dec, &bitstream, enc.reconstructed(), frame_idx);

        if frame_idx > 0 {
            // A VFR gap, sometimes 0 ms (the same millisecond again) and
            // sometimes past a cluster's longest span.
            let lo = u64::from(next_byte());
            let hi = u64::from(next_byte());
            let delta = if (mode & 0x80) != 0 {
                (hi << 8) | lo
            } else {
                lo
            };
            ts_ms = ts_ms.saturating_add(delta);
        }
        webm.write_frame(&bitstream, ts_ms)
            .expect("WebmWriter::write_frame");
    }
    // What closes the file shows the last frame again.
    let closing = enc.repeat_frame();
    assert_av1_matches_nanocodec(&mut dec, &closing, enc.reconstructed(), num_frames);
    let written = webm.bytes_written();
    let end_ms = ts_ms.saturating_add(u64::from(next_byte()));
    let file = webm
        .finish(end_ms)
        .expect("WebmWriter::finish")
        .into_inner();
    assert!(
        file.len() as u64 >= written,
        "WebmWriter::finish shortened the file"
    );

    // Raw bytes as a frame, at an earlier time, are written or refused,
    // never a panic.
    let mut raw = av1::WebmWriter::new(std::io::Cursor::new(Vec::new()), &enc).expect("WebmWriter");
    let _ = raw.write_frame(&bytes, ts_ms);
    let _ = raw.write_frame(&bytes, ts_ms.saturating_sub(1));
    let _ = raw.finish(ts_ms);
    num_frames
}

/// Plays a guest against the display device, which serves its control
/// queue each time the guest notifies it, so `run` does nothing. Returns
/// whether the guest flushed anything to the screen.
fn display_input(input: &str) -> bool {
    let memory = GuestMemory::new(DEVICE_MEMORY).expect("guest memory");
    let mut device = Gpu::new();
    play(input, &memory, |poke| match poke {
        Poke::Set(offset, bytes) => {
            device.write(&memory, offset, bytes);
        }
        Poke::Get(offset, bytes) => device.read(offset, bytes),
        Poke::Run => {}
    });
    let screen = device.screen();
    if let Some(screen) = screen {
        assert_eq!(screen.len(), (WIDTH * HEIGHT * 3) as usize);
    }
    screen.is_some()
}

/// Reads what the VMM says changed on the screen, as `ap`'s window does, in
/// pieces of the size the input's first byte gives, and as whole messages
/// that each say a rectangle. Both must agree on the rectangle that holds
/// every change, which must lie on the screen, or both refuse. Returns
/// whether a change was read.
#[cfg(target_os = "linux")]
fn damage_input(input: &str) -> bool {
    use vmm::gpu::{DAMAGE, HEIGHT, WIDTH};
    let bytes: Vec<u8> = input.chars().map(|c| c as u32 as u8).collect();
    let Some((&piece, stream)) = bytes.split_first() else {
        return false;
    };
    let mut reader = ap::damage::Damage::default();
    let mut read = Ok(None);
    for piece in stream.chunks(usize::from(piece.max(1))) {
        let rect = reader.read(piece);
        let rect = rect.map(|rect| rect.map(|rect| (rect.x, rect.y, rect.width, rect.height)));
        read = match (read, rect) {
            (Ok(Some(changed)), Ok(Some(rect))) => Ok(Some(union(changed, rect))),
            (Ok(changed), Ok(rect)) => Ok(changed.or(rect)),
            (_, Err(reason)) => Err(reason),
            (Err(reason), _) => Err(reason),
        };
        if read.is_err() {
            break;
        }
    }
    let mut whole = Ok(None);
    for message in stream.as_chunks::<DAMAGE>().0 {
        let field = |at: usize| u32::from_le_bytes(message[at..at + 4].try_into().unwrap());
        let [x, y, width, height] = [0, 4, 8, 12].map(field);
        let on = |start: u64, len: u64, size: u32| len > 0 && start + len <= u64::from(size);
        if !on(x.into(), width.into(), WIDTH) || !on(y.into(), height.into(), HEIGHT) {
            whole = Err(());
            break;
        }
        let rect = (x, y, width, height);
        whole = Ok(Some(match whole {
            Ok(Some(changed)) => union(changed, rect),
            _ => rect,
        }));
    }
    match (&read, whole) {
        (Ok(read), Ok(whole)) => assert_eq!(*read, whole, "{input:?}"),
        (Err(_), Err(())) => return false,
        (read, whole) => panic!("{input:?}: read as {read:?}, and whole as {whole:?}"),
    }
    read.is_ok_and(|read| read.is_some())
}

/// The smallest rectangle that holds both, each as x, y, width, and height.
#[cfg(target_os = "linux")]
fn union(one: (u32, u32, u32, u32), other: (u32, u32, u32, u32)) -> (u32, u32, u32, u32) {
    let right = (one.0 + one.2).max(other.0 + other.2);
    let bottom = (one.1 + one.3).max(other.1 + other.3);
    let (x, y) = (one.0.min(other.0), one.1.min(other.1));
    (x, y, right - x, bottom - y)
}

/// `ap`'s window builds only on Linux, where the fuzzer runs.
#[cfg(not(target_os = "linux"))]
fn damage_input(_: &str) -> bool {
    false
}

/// Passes what the VMM says changed on the screen on to two windows, as
/// `ap run`'s [`ap::window::Screens`] does for the windows of a run's
/// desktop, and reads what each gets, as `ap`'s window does. Each must hear
/// of the rectangle that holds every change, when the stream is read whole,
/// or of none past the changes before the first one refused, and then of
/// its stream's end. Why one was refused is told once. Returns whether a
/// change was passed on.
#[cfg(target_os = "linux")]
fn screens_input(input: &str) -> bool {
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;
    use vmm::gpu::{DAMAGE, Rect};
    let bytes: Vec<u8> = input.chars().map(|c| c as u32 as u8).collect();
    let (screen, sharing) = ap::window::Screen::new().unwrap();
    let (told, refused) = mpsc::channel();
    let screens = ap::window::Screens::new(screen, move |reason| told.send(reason).unwrap());
    let screens = screens.unwrap();
    let windows = [(); 2].map(|()| screens.screen().unwrap());
    // The VMM says what changed, and hangs up, as the machine ends. Once a
    // change is refused, the rest is never read.
    let mut vmm = sharing.damage;
    let _ = vmm.write_all(&bytes);
    drop(vmm);
    let whole = ap::damage::Damage::default().read(&bytes);
    let mut before: Option<Rect> = None;
    for message in bytes.as_chunks::<DAMAGE>().0 {
        match ap::damage::Damage::default().read(message) {
            Ok(Some(rect)) => before = Some(before.map_or(rect, |before| before.union(rect))),
            _ => break,
        }
    }
    let mut passed = false;
    for screen in windows {
        let [_, damage] = <[OwnedFd; 2]>::from(screen);
        let mut heard = Vec::new();
        UnixStream::from(damage).read_to_end(&mut heard).unwrap();
        let heard = ap::damage::Damage::default().read(&heard);
        let heard = heard.unwrap_or_else(|reason| panic!("{input:?}: {reason}"));
        match &whole {
            Ok(whole) => assert_eq!(heard, *whole, "{input:?}"),
            Err(_) => {
                let within =
                    |heard: Rect| before.is_some_and(|before| before.union(heard) == before);
                assert!(heard.is_none_or(within), "{input:?}: {heard:?}");
            }
        }
        passed |= heard.is_some();
    }
    assert_eq!(refused.recv().ok(), whole.err(), "{input:?}");
    passed
}

/// `ap`'s window builds only on Linux, where the fuzzer runs.
#[cfg(not(target_os = "linux"))]
fn screens_input(_: &str) -> bool {
    false
}

/// Shows a run's output on the terminal that `ap run` models for an
/// interactive run, and draws it again on a new one, as an `ap attach` gets
/// it. The new one must show the same. A NUL starts each part of `input` but
/// the first. A part's first line gives the size that the terminal takes, in
/// rows and columns, and how many bytes of output it gets at a time. The rest
/// is the output, where a character up to U+00FF is one byte. Returns how many
/// parts left something on the screen.
fn attach_input(input: &str) -> usize {
    use ap::filter::Filter;
    /// The largest screen. A cell costs the same wherever it is, so a larger
    /// one only slows the search.
    const MOST: (u16, u16) = (50, 200);
    let mut filter = Filter::default();
    let mut shown: Option<Terminal> = None;
    let mut drew = 0;
    for part in input.split('\0') {
        let (header, output) = part.split_once('\n').unwrap_or((part, ""));
        let mut words = header.split(' ').map(|word| word.parse().unwrap_or(0));
        let [rows, columns, piece] = [MOST.0, MOST.1, u16::MAX].map(|most| {
            let count = words.next().unwrap_or(0).min(most);
            NonZeroU16::new(count).unwrap_or(NonZeroU16::MIN)
        });
        let shown = shown.get_or_insert_with(|| Terminal::new(rows, columns));
        shown.set_size(rows, columns);
        let mut bytes = Vec::new();
        for c in output.chars() {
            match u8::try_from(c) {
                Ok(byte) => bytes.push(byte),
                Err(_) => bytes.extend(c.encode_utf8(&mut [0; 4]).as_bytes()),
            }
        }
        for piece in bytes.chunks(piece.get().into()) {
            shown.process(&filter.push(piece));
        }
        let mut again = Terminal::new(rows, columns);
        again.process(&Filter::default().push(shown.drawn().as_bytes()));
        assert_same_terminal(input, &again, shown);
        let screens = shown.screens();
        drew += usize::from(screens.iter().any(|screen| !screen.contents().is_empty()));
    }
    drew
}

/// Panics unless a terminal that drew another one again shows the same: each
/// cell of each screen, where and how it draws next, and the modes.
fn assert_same_terminal(input: &str, again: &Terminal, shown: &Terminal) {
    let screens = [again, shown].map(Terminal::screens);
    assert_eq!(screens[0].len(), screens[1].len(), "{input:?}");
    for (again, shown) in screens[0].iter().zip(&screens[1]) {
        assert_eq!(again.size(), shown.size(), "{input:?}");
        let (rows, columns) = shown.size();
        for row in 0..rows.get() {
            for column in 0..columns.get() {
                let [cell, expected] = [again, shown].map(|screen| {
                    let cell = screen.cell(row, column).unwrap();
                    // A cell that nothing was drawn in looks like a space,
                    // but it's never underlined or inverse.
                    let drawn = cell.has_contents();
                    (
                        (if drawn { cell.contents() } else { " " }, cell.is_wide()),
                        (cell.fgcolor(), cell.bgcolor()),
                        (cell.bold(), cell.dim(), cell.italic()),
                        (drawn && cell.underline(), drawn && cell.inverse()),
                    )
                });
                assert_eq!(cell, expected, "{input:?}: row {row}, column {column}");
            }
        }
    }
    // The screens share a cursor, so only the one in use has it.
    let [state, expected] = screens.each_ref().map(|screens| {
        let screen = screens.last().unwrap();
        (
            (screen.cursor_position(), screen.hide_cursor()),
            (screen.attributes_formatted(), screen.input_mode_formatted()),
            screen.alternate_screen(),
        )
    });
    assert_eq!(state, expected, "{input:?}");
    assert_eq!(again.rest(), shown.rest(), "{input:?}");
}

/// Draws a buffer on a canvas, both as the compositor's blitter does and as
/// tiny-skia does. The first line gives the buffer's width, height, stride,
/// and format, where 0 is ARGB8888, then where it goes, then the clip's
/// position and size. The rest of the input is the buffer's pixels. Returns
/// whether tiny-skia could judge the buffer.
#[cfg(target_os = "linux")]
fn blit_input(input: &str) -> bool {
    use compositor::blit::{self, Canvas, Format, Image, Rect};
    /// The canvas: its width, its height, and the bytes of each row, a pixel
    /// more than the width needs.
    const CANVAS: (i32, i32, i32) = (40, 30, 41 * 4);
    let (header, pixels) = input.split_once('\n').unwrap_or((input, ""));
    let mut words = header
        .split_whitespace()
        .map(|word| word.parse().unwrap_or(0));
    let mut next = || words.next().unwrap_or(0);
    let (width, height, stride) = (next(), next(), next());
    let format = match next() {
        0 => Format::Argb8888,
        _ => Format::Xrgb8888,
    };
    let at = (next(), next());
    let clip = Rect {
        x: next(),
        y: next(),
        width: next(),
        height: next(),
    };
    let image = Image {
        pixels: pixels.as_bytes(),
        width,
        height,
        stride,
        format,
    };
    let (canvas_width, canvas_height, canvas_stride) = CANVAS;
    let mut screen: Vec<u8> = (0..canvas_stride * canvas_height)
        .map(|at| at.to_le_bytes()[0].wrapping_mul(7))
        .collect();
    let mut canvas = Canvas {
        pixels: &mut screen,
        width: canvas_width,
        height: canvas_height,
        stride: canvas_stride,
    };
    let expected = oracle::blit(&canvas, &image, at, clip);
    blit::blit(&mut canvas, &image, at, clip);
    if let Some(expected) = &expected {
        assert!(
            oracle::pixels(&canvas) == *expected,
            "the blitter and tiny-skia differ"
        );
    }
    expected.is_some()
}

/// The compositor builds only on Linux, where the fuzzer runs.
#[cfg(not(target_os = "linux"))]
fn blit_input(_: &str) -> bool {
    false
}

/// Plays a guest against the keyboard, then against the pointer, each of
/// which takes its status each time the guest notifies it. `run` has the
/// host send it a move, a click, and a wheel step. Returns whether the
/// guest got any of them.
fn input_input(input: &str) -> bool {
    let mut delivered = false;
    for kind in [Kind::Keyboard, Kind::Pointer] {
        delivered |= play_input(input, Input::new(kind));
    }
    delivered
}

fn play_input(input: &str, mut device: Input) -> bool {
    let memory = GuestMemory::new(DEVICE_MEMORY).expect("guest memory");
    let mut delivered = false;
    let events = [
        Event {
            kind: EV_ABS,
            code: ABS_X,
            value: 1,
        },
        Event {
            kind: EV_ABS,
            code: ABS_Y,
            value: 2,
        },
        Event {
            kind: EV_KEY,
            code: BTN_LEFT,
            value: 1,
        },
        Event {
            kind: EV_REL,
            code: REL_WHEEL,
            value: -1,
        },
    ];
    play(input, &memory, |poke| match poke {
        Poke::Set(offset, bytes) => {
            device.write(&memory, offset, bytes);
        }
        Poke::Get(offset, bytes) => device.read(offset, bytes),
        // A full queue refuses the events, which is a result too.
        Poke::Run => delivered |= device.send(&memory, &events) == Ok(true),
    });
    delivered
}

/// Takes every chain from every queue, and panics if an accepted chain breaks
/// a promise the queue makes.
fn drain(device: &mut Transport, memory: &GuestMemory) -> usize {
    let mut accepted = 0;
    for index in 0..DEVICE_QUEUES {
        let Some(queue) = device.queue(index) else {
            continue;
        };
        while let Ok(Some(chain)) = queue.pop(memory) {
            assert!(chain.buffers.len() <= usize::from(DEVICE_QUEUE_SIZE));
            let mut total = 0;
            for buffer in &chain.buffers {
                total += u64::from(buffer.len);
                let mut bytes = vec![0; buffer.len as usize];
                memory
                    .read(buffer.address, &mut bytes)
                    .expect("an accepted buffer lies inside guest memory");
                if buffer.writable {
                    memory
                        .write(buffer.address, &bytes)
                        .expect("an accepted buffer lies inside guest memory");
                }
            }
            assert!(total <= u64::from(u32::MAX));
            let _ = queue.add_used(memory, chain.head, 0);
            accepted += 1;
        }
    }
    device.signal_used();
    accepted
}

/// Asks a resolver that allows `kagi.com` and its subdomains, from a pool
/// of two addresses, the input as one query, twice, and panics if an answer
/// isn't a reply to it, or the second differs. Each character is the byte
/// of its code point's low eight bits, so that the input can hold any byte.
/// Returns whether it answered.
fn dns_input(input: &str) -> bool {
    let at = [std::net::IpAddr::from([10, 0, 2, 2])];
    let pool = netstack::Pool::new([198, 18, 0, 0].into(), 30);
    let mut resolver = netstack::Resolver::new(&at, pool, |name| {
        name == "kagi.com" || name.ends_with(".kagi.com")
    });
    let query: Vec<u8> = input.chars().map(|c| c as u32 as u8).collect();
    let query = &query[..];
    let Some(answer) = resolver.answer(query) else {
        return false;
    };
    // The same id, a response, and the one question.
    assert_eq!(answer.get(..2), query.get(..2), "{answer:?}");
    assert_eq!(answer[2] & 0x80, 0x80, "{answer:?}");
    assert_eq!(answer.get(4..6), Some(&[0, 1][..]), "{answer:?}");
    assert_eq!(resolver.answer(query), Some(answer));
    true
}

/// Plays a guest on the link of a stack built as the network process
/// builds it, with a fixed seed. Each character up to U+00FF is a byte of a
/// frame, and each past it ends one. Less U+0100, an ending's low two bits
/// say whether the caller takes, refuses, or holds a flow the frame opens,
/// and 3 takes it too. Bit 2 releases the connection held longest, taken if
/// bit 3 is set. The rest is how many milliseconds pass before the stack
/// polls. The last frame needs no ending. Panics if smoltcp's `Interface`
/// doesn't take a flow the stack asks about as that flow, or if smoltcp's
/// wire parsing can't read a frame the stack sends. Returns how many flows it asked about, and frames it sent.
fn frames_input(input: &str) -> (usize, usize) {
    use netstack::{Flow, Stack, Verdict};
    let mut stack = Stack::new(gateway());
    let mut now = Instant::now();
    let mut held = VecDeque::new();
    let (mut asked, mut sent) = (0, 0);
    let mut rest = input;
    loop {
        let end = rest.find(|c: char| c > '\u{ff}');
        let frame: Vec<u8> = rest[..end.unwrap_or(rest.len())]
            .chars()
            .map(|c| c as u32 as u8)
            .collect();
        let ending = end.map(|end| rest[end..].chars().next().expect("a character"));
        let bits = ending.map_or(0, |c| c as u32 - 0x100);
        let verdict = match bits & 3 {
            1 => Verdict::Refuse,
            2 => Verdict::Hold,
            _ => Verdict::Take,
        };
        stack.receive_holding(&frame, now, |flow| {
            same_flow(&frame, flow);
            asked += 1;
            if let (Verdict::Hold, Flow::Tcp { .. }) = (verdict, flow) {
                held.push_back(*flow);
            }
            verdict
        });
        if bits & 4 != 0
            && let Some(flow) = held.pop_front()
        {
            stack.release(flow, bits & 8 != 0, now);
        }
        now += Duration::from_millis(u64::from(bits >> 4));
        stack.poll(now);
        while let Some(frame) = stack.transmit() {
            sent_reads(&frame);
            sent += 1;
        }
        let (Some(end), Some(ending)) = (end, ending) else {
            return (asked, sent);
        };
        rest = &rest[end + ending.len_utf8()..];
    }
}

/// The network process's stack configuration, with a fixed seed, so that
/// the fuzzer's seed alone reproduces a run.
fn gateway() -> netstack::Config {
    ap::network::config(0)
}

/// Panics unless `frame` goes to the stack's MAC address, and a bare smoltcp
/// `Interface` on the stack's addresses takes it as `flow`: a socket that
/// listens at the destination takes the SYN from the source, or a port bound
/// at the destination takes the datagram from the source. The `Interface`
/// checks every checksum, and reads every hop-by-hop option, as the stack's
/// own does, but shares no code with `classify`.
fn same_flow(frame: &[u8], flow: &netstack::Flow) {
    assert_eq!(
        frame.get(..6),
        Some(&gateway().mac[..]),
        "a flow to another MAC address in {frame:x?}"
    );
    assert!(
        interface_takes(frame, flow),
        "smoltcp's Interface doesn't take {flow:?} in {frame:x?}"
    );
}

/// Whether a bare smoltcp `Interface`, given `frame`, takes it as `flow`.
fn interface_takes(frame: &[u8], flow: &netstack::Flow) -> bool {
    use smoltcp::iface::{Config, Interface, SocketSet};
    use smoltcp::phy::{Device, DeviceCapabilities, Medium};
    use smoltcp::socket::{tcp, udp};
    use smoltcp::time::Instant;
    use smoltcp::wire::{EthernetAddress, HardwareAddress, IpCidr};
    use std::net::SocketAddr;

    /// A link that gives the `Interface` one frame, and drops what it sends.
    struct Link(Option<Vec<u8>>);
    struct Rx(Vec<u8>);
    struct Tx;
    impl smoltcp::phy::RxToken for Rx {
        fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
            f(&self.0)
        }
    }
    impl smoltcp::phy::TxToken for Tx {
        fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
            f(&mut vec![0; len])
        }
    }
    impl Device for Link {
        type RxToken<'a> = Rx;
        type TxToken<'a> = Tx;
        fn receive(&mut self, _: Instant) -> Option<(Rx, Tx)> {
            self.0.take().map(|frame| (Rx(frame), Tx))
        }
        fn transmit(&mut self, _: Instant) -> Option<Tx> {
            Some(Tx)
        }
        fn capabilities(&self) -> DeviceCapabilities {
            let mut caps = DeviceCapabilities::default();
            caps.medium = Medium::Ethernet;
            caps.max_transmission_unit = 1514;
            caps
        }
    }

    let mut link = Link(Some(frame.to_vec()));
    let gateway = gateway();
    let mac = HardwareAddress::Ethernet(EthernetAddress(gateway.mac));
    let mut iface = Interface::new(Config::new(mac), &mut link, Instant::ZERO);
    iface.update_ip_addrs(|addrs| {
        let v4 = IpCidr::new(gateway.ipv4.0.into(), gateway.ipv4.1);
        let v6 = IpCidr::new(gateway.ipv6.0.into(), gateway.ipv6.1);
        addrs.push(v4).expect("room for IPv4");
        addrs.push(v6).expect("room for IPv6");
    });
    iface.set_any_ip(true);
    let mut sockets = SocketSet::new(Vec::new());
    match *flow {
        netstack::Flow::Tcp {
            source,
            destination,
        } => {
            let buffer = || tcp::SocketBuffer::new(vec![0; 64]);
            let mut socket = tcp::Socket::new(buffer(), buffer());
            if socket.listen(destination).is_err() {
                return false;
            }
            let handle = sockets.add(socket);
            iface.poll(Instant::ZERO, &mut link, &mut sockets);
            let socket = sockets.get::<tcp::Socket>(handle);
            socket.state() == tcp::State::SynReceived
                && socket.remote_endpoint().map(SocketAddr::from) == Some(source)
                && socket.local_endpoint().map(SocketAddr::from) == Some(destination)
        }
        netstack::Flow::Udp {
            source,
            destination,
        } => {
            let buffer =
                || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY], vec![0; frame.len()]);
            let mut socket = udp::Socket::new(buffer(), buffer());
            if socket.bind(destination.port()).is_err() {
                return false;
            }
            let handle = sockets.add(socket);
            iface.poll(Instant::ZERO, &mut link, &mut sockets);
            let socket = sockets.get_mut::<udp::Socket>(handle);
            socket.recv().is_ok_and(|(_, meta)| {
                SocketAddr::from(meta.endpoint) == source
                    && meta.local_address.map(std::net::IpAddr::from) == Some(destination.ip())
            })
        }
    }
}

/// The IP packet that smoltcp's wire parsing reads in an Ethernet frame,
/// with its checksum checked: its protocol, its addresses, and the bytes
/// after its header and one hop-by-hop header.
fn ip_of(
    frame: &[u8],
) -> Option<(
    smoltcp::wire::IpProtocol,
    smoltcp::wire::IpAddress,
    smoltcp::wire::IpAddress,
    &[u8],
)> {
    use smoltcp::wire::{
        EthernetFrame, EthernetProtocol, IpAddress, IpProtocol, Ipv4Packet, Ipv4Repr,
        Ipv6ExtHeader, Ipv6Packet, Ipv6Repr,
    };
    let ethernet = EthernetFrame::new_checked(frame).ok()?;
    let payload = frame.get(EthernetFrame::<&[u8]>::header_len()..)?;
    match ethernet.ethertype() {
        EthernetProtocol::Ipv4 => {
            let packet = Ipv4Packet::new_checked(payload).ok()?;
            let checksums = smoltcp::phy::ChecksumCapabilities::default();
            let repr = Ipv4Repr::parse(&packet, &checksums).ok()?;
            let from = IpAddress::Ipv4(repr.src_addr);
            Some((
                repr.next_header,
                from,
                repr.dst_addr.into(),
                packet.payload(),
            ))
        }
        EthernetProtocol::Ipv6 => {
            let packet = Ipv6Packet::new_checked(payload).ok()?;
            let repr = Ipv6Repr::parse(&packet).ok()?;
            let (from, to) = (IpAddress::Ipv6(repr.src_addr), repr.dst_addr.into());
            let payload = packet.payload();
            if repr.next_header != IpProtocol::HopByHop {
                return Some((repr.next_header, from, to, payload));
            }
            // The header's length is in units of 8 bytes, less the first.
            let header = Ipv6ExtHeader::new_checked(payload).ok()?;
            let behind = payload.get(8 * (usize::from(header.header_len()) + 1)..)?;
            Some((header.next_header(), from, to, behind))
        }
        _ => None,
    }
}

/// Panics unless smoltcp's wire parsing reads `frame` as ARP, or as TCP,
/// UDP, ICMP, or ICMPv6 over IP, from the stack's MAC address, with every
/// checksum right.
fn sent_reads(frame: &[u8]) {
    assert!(
        sent_parsed(frame).is_some(),
        "smoltcp can't read a frame the stack sent: {frame:x?}"
    );
}

fn sent_parsed(frame: &[u8]) -> Option<()> {
    use smoltcp::phy::ChecksumCapabilities;
    use smoltcp::wire::{
        ArpPacket, ArpRepr, EthernetAddress, EthernetFrame, EthernetProtocol, EthernetRepr,
        Icmpv4Packet, Icmpv4Repr, Icmpv6Packet, Icmpv6Repr, IpAddress, IpProtocol, TcpPacket,
        TcpRepr, UdpPacket, UdpRepr,
    };
    let checked = ChecksumCapabilities::default();
    let ethernet = EthernetFrame::new_checked(frame).ok()?;
    let repr = EthernetRepr::parse(&ethernet).ok()?;
    if repr.src_addr != EthernetAddress(gateway().mac) {
        return None;
    }
    if repr.ethertype == EthernetProtocol::Arp {
        let arp = ArpPacket::new_checked(ethernet.payload()).ok()?;
        return ArpRepr::parse(&arp).ok().map(drop);
    }
    let (protocol, from, to, payload) = ip_of(frame)?;
    match protocol {
        IpProtocol::Tcp => {
            let tcp = TcpPacket::new_checked(payload).ok()?;
            TcpRepr::parse(&tcp, &from, &to, &checked).ok().map(drop)
        }
        IpProtocol::Udp => {
            let udp = UdpPacket::new_checked(payload).ok()?;
            UdpRepr::parse(&udp, &from, &to, &checked).ok().map(drop)
        }
        IpProtocol::Icmp => {
            let icmp = Icmpv4Packet::new_checked(payload).ok()?;
            Icmpv4Repr::parse(&icmp, &checked).ok().map(drop)
        }
        IpProtocol::Icmpv6 => {
            let (IpAddress::Ipv6(from), IpAddress::Ipv6(to)) = (from, to) else {
                return None;
            };
            let icmp = Icmpv6Packet::new_checked(payload).ok()?;
            Icmpv6Repr::parse(&from, &to, &icmp, &checked)
                .ok()
                .map(drop)
        }
        _ => None,
    }
}

/// Decodes the blocks of `input` on one connection, where each character
/// is the byte of its code point, and each past U+00FF ends a block. Each
/// block the decoder accepts, it encodes on a second connection, and panics
/// if decoding that gives other headers. A character that ends a block,
/// less U+0100, is the next table limit of both connections. Returns how
/// many blocks the decoder accepted.
fn hpack_input(input: &str) -> usize {
    use net::hpack::{Decoder, Encoder};
    const LIST_LIMIT: usize = 64 * 1024;
    let mut decoder = Decoder::new(4096, LIST_LIMIT);
    let mut encoder = Encoder::new(4096);
    let mut again = Decoder::new(4096, LIST_LIMIT);
    let mut accepted = 0;
    let mut rest = input;
    loop {
        let end = rest.find(|c: char| c > '\u{ff}');
        let block: Vec<u8> = rest[..end.unwrap_or(rest.len())]
            .chars()
            .map(|c| c as u32 as u8)
            .collect();
        let Ok(headers) = decoder.decode(&block) else {
            return accepted;
        };
        let mut encoded = Vec::new();
        encoder.encode(&headers, &mut encoded);
        assert_eq!(again.decode(&encoded), Ok(headers), "{encoded:x?}");
        accepted += 1;
        let Some(end) = end else {
            return accepted;
        };
        let ending = rest[end..].chars().next().expect("a character");
        let limit = ending as usize - 0x100;
        encoder.set_table_limit(limit);
        decoder.set_table_limit(limit);
        again.set_table_limit(limit);
        rest = &rest[end + ending.len_utf8()..];
    }
}

/// Reads `input` as the bytes of one connection, where each character is
/// the byte of its code point: a client's, if it starts with the preface,
/// and a server's if it doesn't. It writes each frame the reader accepts,
/// and panics if reading what it wrote gives other frames, or if reading
/// `input` a byte at a time does. Its SETTINGS stand in for those the other
/// side sent, so each SETTINGS ACK acknowledges the oldest one that none
/// has yet, as section 6.5.3 of RFC 9113 orders them, and the readers and
/// the writer apply its settings once they pass the ACK. Returns how many
/// frames it accepted.
fn h2_frames_input(input: &str) -> usize {
    use net::h2::{Error, Frame, PREFACE, Reader, Writer};
    const LIST_LIMIT: usize = 64 * 1024;
    let acked = |sent: &mut VecDeque<Vec<(u16, u32)>>, frame: &Frame| match frame {
        Frame::Settings(settings) => {
            sent.push_back(settings.clone());
            None
        }
        Frame::SettingsAck => sent.pop_front(),
        _ => None,
    };
    let bytes: Vec<u8> = input.chars().map(|c| c as u32 as u8).collect();
    let client = bytes.starts_with(PREFACE);
    let reader = || match client {
        true => Reader::client(LIST_LIMIT),
        false => Reader::server(LIST_LIMIT),
    };
    let read = |pieces: &mut dyn Iterator<Item = &[u8]>| {
        let mut reader = reader();
        let mut frames = Vec::new();
        let mut sent = VecDeque::new();
        for piece in pieces {
            reader.push(piece);
            loop {
                match reader.frame() {
                    Ok(Some(frame)) => {
                        if let Some(settings) = acked(&mut sent, &frame) {
                            reader.apply(&settings);
                        }
                        frames.push(frame);
                    }
                    Ok(None) => break,
                    Err(error) => return (frames, Some(error)),
                }
            }
        }
        (frames, None::<Error>)
    };
    let (frames, error) = read(&mut std::iter::once(&bytes[..]));
    let bytewise = read(&mut bytes.chunks(1));
    assert_eq!(bytewise, (frames.clone(), error), "a byte at a time");
    let mut written = if client { PREFACE.to_vec() } else { Vec::new() };
    let mut writer = Writer::new();
    let mut sent = VecDeque::new();
    for frame in &frames {
        writer.write(frame, &mut written);
        if let Some(settings) = acked(&mut sent, frame) {
            writer.apply(&settings);
        }
    }
    let again: (Vec<Frame>, _) = read(&mut std::iter::once(&written[..]));
    assert_eq!(again, (frames.clone(), None), "{written:x?}");
    frames.len()
}

/// Reads `input` as what a client sends, where each character up to U+00FF
/// is the byte of its code point, and gives each frame `Reader::client`
/// reads to a server's `Connection`. The server holds the DATA it takes,
/// and writes the WINDOW_UPDATE frames `updates` gives after each frame
/// and each time it consumes. Each character past U+00FF, less U+0100, is
/// what the server does next. Divided by 6, its remainder picks DATA as
/// long as the quotient or the window, the end of a stream, its
/// RST_STREAM, SETTINGS_INITIAL_WINDOW_SIZE of the quotient squared,
/// SETTINGS_MAX_CONCURRENT_STREAMS of the quotient, or consuming as many
/// bytes as the quotient of the DATA a stream holds. A stream is the
/// quotient's, counting round the streams the client opened, and SETTINGS
/// apply once the client acknowledges them. It stops at the first error.
///
/// It panics if `updates` takes a window past 2^31-1 or gives an increment
/// of 0, if the connection takes DATA past the window it gave the client or
/// refuses DATA for flow control within it, or if `window` gives a stream
/// other than what the client allows. Returns how many frames the
/// connection took, and how many of the server's actions took effect.
fn h2_streams_input(input: &str) -> (usize, usize) {
    let mut server = Server::new();
    let mut bytes = Vec::new();
    for c in input.chars() {
        if c <= '\u{ff}' {
            bytes.push(c as u32 as u8);
            continue;
        }
        if !server.read(&bytes) {
            return (server.taken, server.acted);
        }
        bytes.clear();
        server.act(c as u32 - 0x100);
    }
    server.read(&bytes);
    (server.taken, server.acted)
}

/// Flow-control windows of one direction as the client sees them: the
/// connection's and each stream's, by section 6.9 of RFC 9113.
struct Windows {
    connection: i64,
    streams: BTreeMap<u32, i64>,
    initial: i64,
}

impl Windows {
    fn new() -> Windows {
        Windows {
            connection: 65_535,
            streams: BTreeMap::new(),
            initial: 65_535,
        }
    }

    fn open(&mut self, stream: u32) {
        self.streams.insert(stream, self.initial);
    }

    /// A new SETTINGS_INITIAL_WINDOW_SIZE, by section 6.9.2.
    fn settle(&mut self, initial: u32) {
        let change = i64::from(initial) - self.initial;
        for window in self.streams.values_mut() {
            *window += change;
        }
        self.initial = i64::from(initial);
    }

    /// A WINDOW_UPDATE. Returns the window it grew.
    fn grant(&mut self, stream: u32, increment: u32) -> i64 {
        let window = match stream {
            0 => &mut self.connection,
            _ => self.streams.entry(stream).or_insert(self.initial),
        };
        *window += i64::from(increment);
        *window
    }

    fn take(&mut self, stream: u32, length: usize) {
        self.connection -= length as i64;
        if let Some(window) = self.streams.get_mut(&stream) {
            *window -= length as i64;
        }
    }

    /// How much DATA `stream` may carry.
    fn allows(&self, stream: u32) -> i64 {
        let window = self.streams.get(&stream).copied().unwrap_or(self.initial);
        window.min(self.connection).max(0)
    }
}

/// The server of `h2_streams_input`.
struct Server {
    reader: net::h2::Reader,
    connection: net::h2::Connection,
    /// What the client may send, and what the server may.
    client: Windows,
    server: Windows,
    /// The server's SETTINGS that the client hasn't acknowledged.
    unacked: VecDeque<Vec<(u16, u32)>>,
    /// The streams the connection opened, oldest first.
    opened: Vec<u32>,
    /// The streams the server may still send DATA on.
    open: BTreeSet<u32>,
    /// How many bytes of the DATA it took the server hasn't consumed, by
    /// stream.
    held: BTreeMap<u32, usize>,
    taken: usize,
    acted: usize,
}

impl Server {
    const MAX_WINDOW: i64 = (1 << 31) - 1;
    const MAX_CONCURRENT_STREAMS: u16 = 0x3;
    const INITIAL_WINDOW_SIZE: u16 = 0x4;

    fn new() -> Server {
        Server {
            reader: net::h2::Reader::client(64 * 1024),
            connection: net::h2::Connection::new(),
            client: Windows::new(),
            server: Windows::new(),
            unacked: VecDeque::new(),
            opened: Vec::new(),
            open: BTreeSet::new(),
            held: BTreeMap::new(),
            taken: 0,
            acted: 0,
        }
    }

    /// Reads the frames `bytes` finish. False once the reader or the
    /// connection refuses one.
    fn read(&mut self, bytes: &[u8]) -> bool {
        self.reader.push(bytes);
        loop {
            let taken = match self.reader.frame() {
                Ok(Some(frame)) => self.receive(frame),
                Ok(None) => return true,
                Err(_) => false,
            };
            if !taken {
                return false;
            }
            self.update();
        }
    }

    fn receive(&mut self, frame: net::h2::Frame) -> bool {
        use net::h2::{Error, Event, Frame, Refused};
        let mut length = None;
        match &frame {
            Frame::Data { data, padding, .. } => {
                length = Some((data.len() + padding.map_or(0, |p| usize::from(p) + 1)) as i64)
            }
            Frame::Settings(settings) => {
                for &(id, value) in settings {
                    if id == Self::INITIAL_WINDOW_SIZE {
                        self.server.settle(value);
                    }
                }
            }
            &Frame::WindowUpdate { stream, increment } => {
                self.server.grant(stream, increment);
            }
            _ => {}
        }
        let event = match self.connection.receive(frame) {
            Err(Refused::Connection(error)) => {
                if let (Error::FlowControl, Some(length)) = (error, length) {
                    let window = self.client.connection;
                    assert!(
                        length > window,
                        "the connection refused {length} bytes of DATA within its window of {window}"
                    );
                }
                return false;
            }
            Err(Refused::Stream { stream, error }) => {
                if let (Error::FlowControl, Some(length)) = (error, length) {
                    let window = self.client.streams[&stream].max(0);
                    assert!(
                        length > window,
                        "the connection refused {length} bytes of DATA on stream {stream} within its window of {window}"
                    );
                }
                self.open.remove(&stream);
                None
            }
            Ok(event) => {
                self.taken += 1;
                event
            }
        };
        // DATA the connection took, or refused only for its stream, counts
        // toward the connection's window, by section 6.9.
        if let Some(length) = length {
            assert!(
                length <= self.client.connection,
                "the connection took {length} bytes of DATA past its window of {}",
                self.client.connection
            );
            self.client.connection -= length;
        }
        match event {
            Some(Event::Request { stream, .. }) => {
                self.opened.push(stream);
                self.open.insert(stream);
                self.client.open(stream);
                self.server.open(stream);
            }
            Some(Event::Data { stream, data, .. }) => {
                let length = length.expect("DATA");
                let window = self.client.streams[&stream];
                assert!(
                    length <= window.max(0),
                    "stream {stream} took {length} bytes of DATA past its window of {window}"
                );
                *self.client.streams.get_mut(&stream).expect("a stream") -= length;
                *self.held.entry(stream).or_default() += data.len();
            }
            Some(Event::Reset { stream, .. }) => {
                self.open.remove(&stream);
            }
            Some(Event::Connection(Frame::SettingsAck)) => {
                if let Some(settings) = self.unacked.pop_front() {
                    self.connection.apply(&settings);
                    for &(id, value) in &settings {
                        if id == Self::INITIAL_WINDOW_SIZE {
                            self.client.settle(value);
                        }
                    }
                    self.acted += 1;
                }
            }
            _ => {}
        }
        true
    }

    /// Writes the WINDOW_UPDATE frames due, and checks the windows.
    fn update(&mut self) {
        for frame in self.connection.updates() {
            let net::h2::Frame::WindowUpdate { stream, increment } = frame else {
                panic!("updates gave {frame:?}");
            };
            assert_ne!(
                increment, 0,
                "updates gave stream {stream} an increment of 0"
            );
            let window = self.client.grant(stream, increment);
            assert!(
                window <= Self::MAX_WINDOW,
                "updates took the window of stream {stream} to {window}"
            );
        }
        self.check();
    }

    /// Panics unless `window` gives each stream what the client allows, or
    /// nothing once the server may no longer send on it.
    fn check(&self) {
        for &stream in &self.opened {
            let window = self.connection.window(stream) as i64;
            let allowed = match self.open.contains(&stream) {
                true => self.server.allows(stream),
                false => 0,
            };
            assert_eq!(
                window, allowed,
                "window gives stream {stream} {window} bytes, and the client allows {allowed}"
            );
        }
    }

    /// Does what `action` says, as `h2_streams_input` reads it.
    fn act(&mut self, action: u32) {
        use net::h2::Frame;
        let (kind, quotient) = (action % 6, action / 6);
        let picked = match self.opened.len() {
            0 => None,
            count => Some(self.opened[quotient as usize % count]),
        };
        let frame = match (kind, picked) {
            (0, Some(stream)) => {
                let length = (quotient as usize).min(self.connection.window(stream));
                Frame::Data {
                    stream,
                    data: vec![0; length],
                    padding: None,
                    end_stream: false,
                }
            }
            (1, Some(stream)) => Frame::Data {
                stream,
                data: Vec::new(),
                padding: None,
                end_stream: true,
            },
            (2, Some(stream)) => Frame::RstStream { stream, code: 0 },
            (3, _) => {
                let initial = i64::from(quotient).pow(2).min(Self::MAX_WINDOW);
                self.unacked
                    .push_back(vec![(Self::INITIAL_WINDOW_SIZE, initial as u32)]);
                return;
            }
            (4, _) => {
                self.unacked
                    .push_back(vec![(Self::MAX_CONCURRENT_STREAMS, quotient)]);
                return;
            }
            (5, Some(stream)) => {
                let held = self.held.entry(stream).or_default();
                let bytes = (quotient as usize).min(*held);
                if bytes > 0 {
                    *held -= bytes;
                    self.connection.consumed(stream, bytes);
                    self.acted += 1;
                }
                self.update();
                return;
            }
            _ => return,
        };
        if !self.connection.send(&frame) {
            return;
        }
        self.acted += 1;
        match frame {
            Frame::Data {
                stream,
                data,
                end_stream,
                ..
            } => {
                self.server.take(stream, data.len());
                if end_stream {
                    self.open.remove(&stream);
                }
            }
            Frame::RstStream { stream, .. } => {
                self.open.remove(&stream);
            }
            _ => {}
        }
        self.check();
    }
}

/// Feeds `input` to the name check of a connection attributed to
/// `host.ap.internal`, whole and in pieces, and panics if the two disagree,
/// or if what passes isn't the start of `input`. Returns whether it all
/// passed.
fn name_check_input(input: &str) -> bool {
    let bytes: Vec<u8> = input.chars().map(|c| c as u32 as u8).collect();
    let checked = |piece: usize| {
        let mut check = net::NameCheck::new("host.ap.internal");
        let mut passed = Vec::new();
        for chunk in bytes.chunks(piece) {
            if check.feed(chunk, &mut passed).is_err() {
                return (passed, false);
            }
        }
        (passed, !check.holding())
    };
    let whole = checked(bytes.len().max(1));
    for piece in [1, 1 + bytes.len() % 13] {
        let pieces = checked(piece);
        assert_eq!(whole.1, pieces.1, "in pieces of {piece}");
        if whole.1 {
            assert_eq!(whole.0, pieces.0, "in pieces of {piece}");
        }
    }
    assert!(bytes.starts_with(&whole.0), "{:?}", whole.0);
    // httparse, as a server would, reads the first request on its own. If
    // it finds one whose `Host` doesn't agree, none of that head passed.
    let mut headers = [httparse::EMPTY_HEADER; 128];
    let mut request = httparse::Request::new(&mut headers);
    if let Ok(httparse::Status::Complete(head)) = request.parse(&bytes) {
        let hosts: Vec<_> = (request.headers.iter())
            .filter(|header| header.name.eq_ignore_ascii_case("host"))
            .collect();
        if !matches!(hosts[..], [host] if names_host(host.value)) {
            assert!(
                whole.0.len() < head,
                "a head for another host passed: {:?}",
                whole.0
            );
        }
    }
    // hyper, as a server would, reads every request that passed.
    same_requests(&whole.0, &checked_requests(&whole.0));
    whole.1 && whole.0 == bytes
}

/// Whether a `Host` header's value names `host.ap.internal`.
fn names_host(value: &[u8]) -> bool {
    let value = value.trim_ascii().to_ascii_lowercase();
    let colon = value.iter().rposition(|&byte| byte == b':');
    let (name, port) = value.split_at(colon.unwrap_or(value.len()));
    let port_ok = port.iter().skip(1).all(u8::is_ascii_digit);
    port_ok && name.strip_suffix(b".").unwrap_or(name) == b"host.ap.internal"
}

/// A request that a reader took from a stream: the offset just after its
/// last byte, its method, and its `Host` values, escaped.
#[derive(Debug, PartialEq)]
struct Framed {
    end: usize,
    method: String,
    hosts: Vec<String>,
}

/// The requests that the name check of a connection to `host.ap.internal`
/// reads from `passed`, fed to it one byte at a time. A request ends where
/// the check holds nothing.
fn checked_requests(passed: &[u8]) -> Vec<Framed> {
    let mut check = net::NameCheck::requests("host.ap.internal");
    let mut requests = Vec::new();
    let mut start = 0;
    for end in 1..=passed.len() {
        if check.feed(&passed[end - 1..end], &mut Vec::new()).is_err() {
            break;
        }
        if check.holding() {
            continue;
        }
        let mut headers = [httparse::EMPTY_HEADER; 128];
        let mut head = httparse::Request::new(&mut headers);
        let _ = head.parse(&passed[start..end]);
        requests.push(Framed {
            end,
            method: head.method.unwrap_or_default().to_owned(),
            hosts: (head.headers.iter())
                .filter(|header| header.name.eq_ignore_ascii_case("host"))
                .map(|header| header.value.escape_ascii().to_string())
                .collect(),
        });
        start = end;
    }
    requests
}

/// Panics unless hyper's HTTP/1.1 server, reading `passed` one byte at a
/// time, reads the same requests as `ours`, up to where it stops reading,
/// and each names `host.ap.internal`.
fn same_requests(passed: &[u8], ours: &[Framed]) {
    let (theirs, stop, refused) = served_requests(passed);
    let read = (ours.iter())
        .take_while(|request| stop.is_none_or(|stop| request.end < stop))
        .count();
    let named = (theirs.iter())
        .all(|request| matches!(&request.hosts[..], [host] if names_host(host.as_bytes())));
    assert!(
        ours.starts_with(&theirs) && theirs.len() >= read && named && refused.is_none(),
        "{}: crates/net {ours:?}, hyper {theirs:?}, which stopped at {stop:?} and refused a body at {refused:?}",
        passed.escape_ascii(),
    );
}

/// A stream that a server reads from `bytes`, as far as `fed`, and how far
/// it got. Once `fed` is past `bytes`, it ends. What the server writes goes
/// nowhere.
struct Pipe<'a> {
    bytes: &'a [u8],
    fed: Rc<Cell<usize>>,
    read: Rc<Cell<usize>>,
}

impl Pipe<'_> {
    /// The next bytes fed, up to `room` of them, which are then read, or
    /// none once it ends.
    fn next(&self, room: usize) -> Poll<&[u8]> {
        let (read, fed) = (self.read.get(), self.fed.get());
        let available = fed.min(self.bytes.len());
        if read == available && fed <= self.bytes.len() {
            return Poll::Pending;
        }
        let end = available.min(read + room);
        self.read.set(end);
        Poll::Ready(&self.bytes[read..end])
    }
}

impl hyper::rt::Read for Pipe<'_> {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        mut buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<std::io::Result<()>> {
        let room = buf.remaining();
        self.next(room).map(|bytes| {
            buf.put_slice(bytes);
            Ok(())
        })
    }
}

impl hyper::rt::Write for Pipe<'_> {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Poll::Ready(Ok(buf.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl tokio::io::AsyncRead for Pipe<'_> {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.next(buf.remaining()).map(|bytes| {
            buf.put_slice(bytes);
            Ok(())
        })
    }
}

impl tokio::io::AsyncWrite for Pipe<'_> {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Poll::Ready(Ok(buf.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// The requests that hyper's HTTP/1.1 server reads from `passed`, fed to it
/// one byte at a time, the offset where it stopped reading, if it did, and
/// the offset where it refused a body, if it did. Since the stream never
/// ends, only a body's framing makes it refuse one, or chunk extensions of
/// more than 16 KiB in all, which hyper limits and the fuzzer never makes.
/// A request ends where hyper has read all of its body.
fn served_requests(passed: &[u8]) -> (Vec<Framed>, Option<usize>, Option<usize>) {
    use hyper::body::{Body, Bytes, Frame, Incoming};
    use std::cell::RefCell;
    use std::convert::Infallible;
    use std::pin::pin;
    use std::task::Waker;

    /// An empty response body.
    struct Nothing;
    impl Body for Nothing {
        type Data = Bytes;
        type Error = Infallible;
        fn poll_frame(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
            Poll::Ready(None)
        }
        fn is_end_stream(&self) -> bool {
            true
        }
    }

    let fed = Rc::new(Cell::new(0));
    let read = Rc::new(Cell::new(0));
    let served = Rc::new(RefCell::new(Vec::new()));
    let refused = Rc::new(Cell::new(None));
    let service = {
        let (fed, served, refused) = (fed.clone(), served.clone(), refused.clone());
        hyper::service::service_fn(move |request: hyper::Request<Incoming>| {
            let (fed, served, refused) = (fed.clone(), served.clone(), refused.clone());
            async move {
                let method = request.method().as_str().to_owned();
                let hosts = (request.headers().get_all(hyper::header::HOST).iter())
                    .map(|value| value.as_bytes().escape_ascii().to_string())
                    .collect();
                let mut body = request.into_body();
                loop {
                    match std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
                        None => {
                            let end = fed.get();
                            served.borrow_mut().push(Framed { end, method, hosts });
                            break;
                        }
                        Some(Ok(_)) => {}
                        Some(Err(_)) => {
                            refused.set(Some(fed.get()));
                            break;
                        }
                    }
                }
                Ok::<_, Infallible>(hyper::Response::new(Nothing))
            }
        })
    };
    let stream = Pipe {
        bytes: passed,
        fed: fed.clone(),
        read: read.clone(),
    };
    // As many headers and bytes as the name check reads, in heads and in
    // trailers, so that hyper refuses fewer of those that the check passes.
    let mut connection = pin!(
        hyper::server::conn::http1::Builder::new()
            .max_headers(128)
            .max_header_size(64 * 1024)
            .serve_connection(stream, service)
    );
    let mut cx = Context::from_waker(Waker::noop());
    for end in 0..=passed.len() {
        fed.set(end);
        // Hyper may stop to let other tasks run, so it has read all it can
        // only once it makes no progress for a few polls in a row.
        let mut idle = 0;
        while idle < 4 {
            let before = (read.get(), served.borrow().len());
            if connection.as_mut().poll(&mut cx).is_ready() {
                return (served.take(), Some(end), refused.get());
            }
            idle = match (read.get(), served.borrow().len()) == before {
                true => idle + 1,
                false => 0,
            };
        }
    }
    (served.take(), None, refused.get())
}

/// Feeds `input`, as the guest's requests on a decrypted connection to
/// `host.ap.internal`, to the request check, whole and in pieces, under a
/// rule that allows paths under `/allowed`. Panics if the two disagree, if
/// what passes isn't the start of `input`, or if any of the head of a first
/// request that the rules deny passed. Returns whether it all passed.
fn request_check_input(input: &str) -> bool {
    let bytes: Vec<u8> = input.chars().map(|c| c as u32 as u8).collect();
    let checked = |piece: usize| {
        let mut check = net::NameCheck::requests("host.ap.internal");
        let mut passed = Vec::new();
        for chunk in bytes.chunks(piece) {
            if (check.feed_deciding(chunk, &mut passed, &mut |target| allowed(target))).is_err() {
                return (passed, false);
            }
        }
        (passed, !check.holding())
    };
    let whole = checked(bytes.len().max(1));
    for piece in [1, 1 + bytes.len() % 13] {
        let pieces = checked(piece);
        assert_eq!(whole.1, pieces.1, "in pieces of {piece}");
        if whole.1 {
            assert_eq!(whole.0, pieces.0, "in pieces of {piece}");
        }
    }
    assert!(bytes.starts_with(&whole.0), "{:?}", whole.0);
    let mut headers = [httparse::EMPTY_HEADER; 128];
    let mut request = httparse::Request::new(&mut headers);
    if let Ok(httparse::Status::Complete(head)) = request.parse(&bytes)
        && !request.path.is_some_and(allowed)
    {
        assert!(
            whole.0.len() < head,
            "a head the rules deny passed: {:?}",
            whole.0
        );
    }
    whole.1 && whole.0 == bytes
}

/// Whether the rules of the request check targets, which allow paths under
/// `/allowed` on `host.ap.internal`, allow a request for `target` there.
fn allowed(target: &str) -> bool {
    static RULES: OnceLock<agentfile::Network> = OnceLock::new();
    let network = RULES.get_or_init(|| {
        let rules = "AGENT claude\nNETWORK -\nNETWORK +https://host.ap.internal/allowed\n";
        agentfile::Network::read(&agentfile::parse(rules).unwrap()).unwrap()
    });
    let connection = net::Connection {
        name: Some("host.ap.internal"),
        address: std::net::Ipv4Addr::LOCALHOST.into(),
        port: 443,
        request: Some(net::Request {
            scheme: agentfile::Scheme::Https,
            target,
        }),
        on_your_host: false,
    };
    net::proxied(network, &[], &connection).allows()
}

/// Feeds `input`, as the guest's side of a decrypted HTTP/2 connection to
/// `host.ap.internal`, to the HTTP/2 request check, whole and in pieces,
/// under the rules of [`allowed`]. Panics if the two disagree, or unless
/// the `h2` crate's server reads what passed as the requests the check
/// allowed. Returns whether it all passed.
fn http2_check_input(input: &str) -> bool {
    let bytes: Vec<u8> = input.chars().map(|c| c as u32 as u8).collect();
    let checked = |piece: usize| {
        let mut check = net::NameCheck::http2("host.ap.internal");
        let mut passed = Vec::new();
        let mut asked = Vec::new();
        let mut decide = |path: &str| {
            let allows = allowed(path);
            asked.push((path.to_owned(), allows));
            allows
        };
        let mut fed = Ok(());
        for chunk in bytes.chunks(piece) {
            fed = check.feed_deciding(chunk, &mut passed, &mut decide);
            if fed.is_err() {
                break;
            }
        }
        let holding = check.holding();
        (passed, asked, fed, holding)
    };
    let whole = checked(bytes.len().max(1));
    for piece in [1, 1 + bytes.len() % 13] {
        assert_eq!(checked(piece), whole, "in pieces of {piece}");
    }
    let (passed, asked, fed, holding) = whole;
    let allows: Vec<&str> = (asked.iter())
        .filter(|(_, allows)| *allows)
        .map(|(path, _)| &path[..])
        .collect();
    same_http2(&bytes, &passed, &allows, fed.is_err());
    fed.is_ok() && !holding
}

/// What the `h2` crate's server read of one request: its stream, its
/// `:authority`, its `Host` values, escaped, its `:path`, and its body.
#[derive(Debug, PartialEq)]
struct Served {
    stream: u32,
    authority: Option<String>,
    hosts: Vec<String>,
    path: String,
    body: Vec<u8>,
    /// The guest ended the stream, so the body is whole.
    ended: bool,
}

/// Panics unless the `h2` crate's server, reading `passed`, serves the
/// requests for `allows`, in order, each naming `host.ap.internal`, and
/// reads each as it reads the same stream from `input`, what the guest
/// sent. Where the check refused, the last request it allowed may not have
/// passed. Where the server stopped reading, it serves the first of them.
fn same_http2(input: &[u8], passed: &[u8], allows: &[&str], refused: bool) {
    let (theirs, stopped) = served_http2(passed);
    let (sent, _) = served_http2(input);
    let paths: Vec<&str> = theirs.iter().map(|served| &served.path[..]).collect();
    let last = allows.len().saturating_sub(usize::from(refused));
    let ordered = match stopped {
        true => allows.starts_with(&paths),
        false => paths == allows || paths == allows[..last],
    };
    let named = theirs.iter().all(|served| {
        let mut names = served.authority.iter().chain(&served.hosts).peekable();
        names.peek().is_some() && names.all(|name| names_host(name.as_bytes()))
    });
    let same = theirs.iter().all(|theirs| {
        let Some(sent) = sent.iter().find(|sent| sent.stream == theirs.stream) else {
            return true;
        };
        let (short, long) = match theirs.body.len() <= sent.body.len() {
            true => (theirs, sent),
            false => (sent, theirs),
        };
        let whole = !short.ended || short.body.len() == long.body.len();
        let (authority, hosts) = (&theirs.authority, &theirs.hosts);
        (authority, hosts, &theirs.path) == (&sent.authority, &sent.hosts, &sent.path)
            && long.body.starts_with(&short.body)
            && whole
    });
    assert!(
        ordered && named && same,
        "{}: crates/net allowed {allows:?}, and h2 served {theirs:?}, stopping {stopped}, of what passed, and {sent:?} of what the guest sent",
        input.escape_ascii(),
    );
}

/// The requests that the `h2` crate's server accepts from `bytes`, fed to
/// it one byte at a time, then the stream's end, and whether it stopped
/// reading before that end. It never answers, and allows what the HTTP/2
/// request check does: frames of any length, and a header table and
/// header lists as large as a head may be.
fn served_http2(bytes: &[u8]) -> (Vec<Served>, bool) {
    use std::pin::pin;
    use std::task::Waker;

    const HEAD_LIMIT: u32 = 64 * 1024;
    let fed = Rc::new(Cell::new(0));
    let read = Rc::new(Cell::new(0));
    let stream = Pipe {
        bytes,
        fed: fed.clone(),
        read: read.clone(),
    };
    let mut handshake = pin!(
        h2::server::Builder::new()
            .max_frame_size((1 << 24) - 1)
            .header_table_size(HEAD_LIMIT)
            .max_header_list_size(u32::MAX)
            .initial_window_size((1 << 31) - 1)
            .initial_connection_window_size((1 << 31) - 1)
            .handshake::<_, &'static [u8]>(stream)
    );
    let mut connection = None;
    let mut open = true;
    let mut served: Vec<Served> = Vec::new();
    // Each body still coming, with the request's index, and the stream's
    // response, which is kept so that the server doesn't reset the stream.
    let mut bodies = Vec::new();
    let mut cx = Context::from_waker(Waker::noop());
    for end in 0..=bytes.len() + 1 {
        fed.set(end);
        // The server has read all it can once it makes no progress for a
        // few polls in a row.
        let mut idle = 0;
        while idle < 4 {
            let size = |served: &[Served]| served.iter().map(|s| s.body.len()).sum::<usize>();
            let before = (read.get(), served.len(), size(&served), bodies.len());
            match &mut connection {
                None if open => match handshake.as_mut().poll(&mut cx) {
                    Poll::Ready(Ok(handshaken)) => connection = Some(handshaken),
                    Poll::Ready(Err(_)) => open = false,
                    Poll::Pending => {}
                },
                Some(accepting) if open => match accepting.poll_accept(&mut cx) {
                    Poll::Ready(Some(Ok((request, respond)))) => {
                        let escaped = |value: &[u8]| value.escape_ascii().to_string();
                        let uri = request.uri();
                        served.push(Served {
                            stream: respond.stream_id().as_u32(),
                            authority: uri.authority().map(|a| a.as_str().to_owned()),
                            hosts: (request.headers().get_all("host").iter())
                                .map(|value| escaped(value.as_bytes()))
                                .collect(),
                            path: (uri.path_and_query())
                                .map_or(String::new(), |path| path.as_str().to_owned()),
                            body: Vec::new(),
                            ended: false,
                        });
                        bodies.push((served.len() - 1, request.into_body(), respond));
                    }
                    Poll::Ready(_) => open = false,
                    Poll::Pending => {}
                },
                _ => {}
            }
            bodies.retain_mut(|(at, body, _)| match body.poll_data(&mut cx) {
                Poll::Ready(Some(Ok(data))) => {
                    served[*at].body.extend_from_slice(&data);
                    let _ = body.flow_control().release_capacity(data.len());
                    true
                }
                Poll::Ready(Some(Err(_))) => false,
                Poll::Ready(None) => {
                    served[*at].ended = true;
                    false
                }
                Poll::Pending => true,
            });
            let after = (read.get(), served.len(), size(&served), bodies.len());
            idle = if after == before { idle + 1 } else { 0 };
        }
        if !open {
            return (served, end <= bytes.len());
        }
    }
    (served, false)
}

/// Decides each `> <name> <address> <port> [<scheme> <target>]` line, with
/// `-` for no name, under the `NETWORK` lines of the input, and panics if a
/// decision breaks a promise of the evaluation, or a URL rule can never
/// match. Returns how many it made.
fn net_input(input: &str) -> usize {
    let (connections, lines): (Vec<&str>, Vec<&str>) =
        input.lines().partition(|line| line.starts_with("> "));
    let Ok(instructions) = agentfile::parse(&format!("AGENT claude\n{}", lines.join("\n"))) else {
        return 0;
    };
    let Ok(network) = agentfile::Network::read(&instructions) else {
        return 0;
    };
    for rule in &network.rules {
        if let agentfile::Destination::Url { path, .. } = &rule.destination {
            rule_path_can_match(path);
        }
    }
    let mut reversed = network.rules.clone();
    reversed.reverse();
    let mut decided = 0;
    for line in connections {
        let words: Vec<&str> = line[2..].split(' ').collect();
        let (Some(address), Some(port)) = (
            words.get(1).and_then(|word| word.parse().ok()),
            words.get(2).and_then(|word| word.parse().ok()),
        ) else {
            continue;
        };
        let request = match (words.get(3), words.get(4)) {
            (Some(&"https"), Some(target)) => Some((agentfile::Scheme::Https, *target)),
            (Some(&"http"), Some(target)) => Some((agentfile::Scheme::Http, *target)),
            _ => None,
        };
        let connection = net::Connection {
            name: words.first().filter(|name| **name != "-").copied(),
            address,
            port,
            request: request.map(|(scheme, target)| net::Request { scheme, target }),
            on_your_host: false,
        };
        if let Some((_, target)) = request {
            let path = target.split(['?', '#']).next().unwrap_or_default();
            same_path(path, net::normalize_path(path).as_deref());
            // The path `decide` matches URL rules against is one too.
            if let Some(ours) = net::request_path(target) {
                assert!(path.starts_with('/'), "{target:?}: accepted {ours:?}");
                assert!(!target.contains('#'), "{target:?}: accepted {ours:?}");
                same_path(path, Some(&ours));
            }
            if let Some(normal) = net::normalize_path(target) {
                assert_eq!(net::normalize_path(&normal).as_ref(), Some(&normal));
            }
        }
        let decision = net::decide(&network.rules, network.default, &connection);
        match decision.by {
            net::By::Rule(rule) => assert_eq!(rule.sign, decision.sign),
            net::By::Default => assert_eq!(decision.sign, network.default),
            net::By::Path => assert_eq!(decision.sign, agentfile::Sign::Deny),
        }
        // Line order never matters, though of equally specific rules that
        // agree, either can be the one named.
        let other = net::decide(&reversed, network.default, &connection);
        assert_eq!(other.sign, decision.sign);
        match (decision.by, other.by) {
            (net::By::Rule(one), net::By::Rule(two)) => assert_eq!(one.sign, two.sign),
            (one, two) => assert_eq!(one, two),
        }
        if let Some(name) = connection.name {
            narrowed_agrees(&network, &connection, &decision, name);
        }
        decided += 1;
    }
    decided
}

/// A URL rule's `path` is one the proxy reads from a request, unchanged
/// but for the escapes it decodes before it compares, so a request for it
/// can match the rule.
fn rule_path_can_match(path: &str) {
    let decoded = agentfile::unescape_unreserved(path).expect(path);
    assert!(
        net::request_path(path) == Some(decoded),
        "{path:?}: the proxy refuses or changes it, so the rule can never match"
    );
}

/// Whether the proxy decrypts a connection to `name`, which `decision`
/// decided, because a `+` rule has a narrower `-` rule beneath it, as the
/// promises say. When a `+` host rule allows it, and the rules deny a name
/// that rule reaches, which a client could ask for on the same connection,
/// it is decrypted. A name it decrypts never counts as one that the rules
/// allow on every connection.
fn narrowed_agrees(
    network: &agentfile::Network,
    connection: &net::Connection,
    decision: &net::Decision,
    name: &str,
) {
    let narrowed = net::narrowed(network, &[], name, connection.port);
    if narrowed {
        assert!(!network.allows(name), "{name} is decrypted and allowed");
    }
    let broad = match decision.by {
        net::By::Rule(agentfile::NetworkRule {
            sign: agentfile::Sign::Allow,
            destination: agentfile::Destination::Host { name, .. },
        }) => name,
        _ => return,
    };
    for rule in &network.rules {
        let (agentfile::Destination::Host { name: other, .. }
        | agentfile::Destination::Url { host: other, .. }) = &rule.destination
        else {
            continue;
        };
        let reached = other == broad || other.ends_with(&format!(".{broad}"));
        let reused = net::Connection {
            name: Some(other),
            request: None,
            ..*connection
        };
        let denied = net::decide(&network.rules, network.default, &reused).sign;
        if reached && denied == agentfile::Sign::Deny {
            assert!(narrowed, "{name} carries a request for {other} unread");
        }
    }
}

/// A path normalizes as iri-string normalizes the path of
/// `http://h<path>`, and one that only a broken escape keeps from being a
/// URI's path has no normal form. Only an empty path or one that starts with
/// `/` is the whole path of such a URI.
fn same_path(path: &str, ours: Option<&str>) {
    if !path.is_empty() && !path.starts_with('/') {
        return;
    }
    let uri = format!("http://h{path}");
    let theirs = iri_string::types::UriStr::new(&uri)
        .ok()
        .map(|uri| uri.normalize().to_string()["http://h".len()..].to_string());
    // RFC 3986 section 3.3 allows these, `/`, and escapes in a path.
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/%".contains(&b);
    if theirs.is_some() || path.bytes().all(allowed) {
        assert!(
            ours == theirs.as_deref(),
            "{path:?}: crates/net {ours:?}, iri-string {theirs:?}"
        );
    }
}

/// The blob `a\n`, which every ref in the git target's corpus names.
const GIT_BLOB: &str = "78981922613b2afb6025042ff6bd878ac1994e85";

/// Two texts for the diff target, each in a file of this process's own, so
/// `git` reads them.
fn diff_files() -> &'static (PathBuf, PathBuf) {
    static FILES: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();
    FILES.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/fuzz-diff")
            .join(std::process::id().to_string());
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("the fuzz directory");
        (root.join("old"), root.join("new"))
    })
}

/// Diffs the text before the first `\x01` with the text after it, as `ap
/// diff` and as `git diff --no-index` do, and panics where their hunks
/// differ. Returns how many bytes of hunks there were.
fn diff_input(input: &str) -> usize {
    let (old, new) = input.split_once('\x01').unwrap_or((input, ""));
    let (a, b) = diff_files();
    fs::write(a, old).expect("the fuzz directory");
    fs::write(b, new).expect("the fuzz directory");
    let root = a.parent().expect("the fuzz directory");
    let out = git(root)
        .args([
            "diff",
            "--no-index",
            "--no-color",
            "--no-ext-diff",
            "old",
            "new",
        ])
        .output()
        .expect("git");
    let text = out.stdout;
    // `ap diff` prints one line for a binary file, as git does, and has
    // no hunks to compare.
    let binary = |text: &str| text.as_bytes()[..text.len().min(8000)].contains(&0);
    if binary(old) || binary(new) {
        return 0;
    }
    let theirs = match text.windows(3).position(|window| window == b"\n@@") {
        Some(at) => text[at + 1..].to_vec(),
        None => Vec::new(),
    };
    same_hunks(
        input,
        &ap::unified::hunks(old.as_bytes(), new.as_bytes()),
        &theirs,
    );
    theirs.len()
}

fn same_hunks(input: &str, ours: &[u8], theirs: &[u8]) {
    assert!(
        ours == theirs,
        "ap diff's hunks differ from git's for {input:?}:\n{}\ngit's:\n{}",
        String::from_utf8_lossy(ours),
        String::from_utf8_lossy(theirs)
    );
}

/// The name of the loose object the git target plants.
const GIT_PLANTED: &str = "fe00000000000000000000000000000000000000";

/// A repository holding one blob and `refs/heads/main`, for this process
/// alone, since each input rewrites it.
fn git_repo() -> &'static Path {
    static REPO: OnceLock<PathBuf> = OnceLock::new();
    REPO.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/fuzz-git")
            .join(std::process::id().to_string());
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("the fuzz repository");
        let init = git(&root).args(["init", "-q", "-b", "main"]).status();
        assert!(init.expect("git").success(), "git init");
        fs::write(root.join("a"), "a\n").expect("the fuzz repository");
        let hash = git(&root).args(["hash-object", "-w", "a"]).output();
        assert_eq!(
            hash.expect("git").stdout,
            format!("{GIT_BLOB}\n").as_bytes()
        );
        fs::write(root.join(".git/refs/heads/main"), format!("{GIT_BLOB}\n"))
            .expect("the fuzz repository");
        root
    })
}

/// `git` in `root`, reading no configuration but the repository's own.
fn git(root: &Path) -> Command {
    let mut git = Command::new("git");
    git.current_dir(root)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    git
}

/// What `git` prints, or `None` if it fails.
fn git_says(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let out = git(root).args(args).output().expect("git");
    out.status.success().then_some(out.stdout)
}

/// Reads the input as `crates/git` and as `git` do, and panics where they
/// differ. The input is a loose ref, then `packed-refs`, then the
/// uncompressed bytes of a loose object. Returns how many of the three git
/// accepted.
fn git_input(input: &str) -> usize {
    let root = git_repo();
    let dir = root.join(".git");
    let repo = git::Repository::at(&dir);
    let mut accepted = 0;

    let fuzz = dir.join("refs/heads/fuzz");
    fs::write(&fuzz, input).expect("the fuzz repository");
    let theirs = git_says(root, &["rev-parse", "--verify", "-q", "refs/heads/fuzz"]);
    let ours = repo.resolve("refs/heads/fuzz");
    accepted += usize::from(theirs.is_some());
    same_ref(input, ours, theirs);
    fs::remove_file(&fuzz).expect("the fuzz repository");

    fs::write(dir.join("packed-refs"), input).expect("the fuzz repository");
    // With a pattern, git seeks past records it never parses, so it lists
    // every ref, and the crate's are those under `refs/`.
    let theirs = git_says(root, &["for-each-ref", "--format=%(refname) %(objectname)"])
        .map(|listed| under_refs(&listed));
    let ours = repo.refs().map(|refs| {
        let mut listed = String::new();
        for (name, _) in refs {
            let id = repo.resolve(&name).ok().flatten();
            let id = id.map_or("?".to_string(), |id| id.to_string());
            listed.push_str(&format!("{name} {id}\n"));
        }
        listed.into_bytes()
    });
    accepted += usize::from(theirs.is_some());
    same_list(input, ours, theirs);
    fs::remove_file(dir.join("packed-refs")).expect("the fuzz repository");

    let object = dir.join("objects/fe").join(&GIT_PLANTED[2..]);
    fs::create_dir_all(object.parent().unwrap()).expect("the fuzz repository");
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(input.as_bytes(), 1);
    fs::write(&object, compressed).expect("the fuzz repository");
    let id = git::Id::from_hex(GIT_PLANTED).unwrap();
    let ours = repo.loose_object(&id);
    let kind = git_says(root, &["cat-file", "-t", GIT_PLANTED]);
    accepted += usize::from(kind.is_some());
    // Where git reads a type and the crate reads each, they agree.
    if let (Some(kind), Ok(commits)) = (&kind, repo.commits()) {
        assert_eq!(commits.contains(&id), kind == b"commit\n", "{input:?}");
    }
    // `git cat-file` reads a size that disagrees with the data leniently,
    // where the crate follows `git fsck`, so only what the crate accepts must
    // match exactly.
    match (ours, kind) {
        (Ok(Some(object)), Some(kind)) => {
            assert_eq!(format!("{}\n", object.kind).as_bytes(), kind, "{input:?}");
            let kind = object.kind.to_string();
            let data = git_says(root, &["cat-file", &kind, GIT_PLANTED]);
            assert_eq!(Some(&object.data), data.as_ref(), "{input:?}");
            written_input(&repo, &object, input);
        }
        (Ok(Some(_)), None) => panic!("crates/git reads an object git refuses: {input:?}"),
        (Err(git::Error::Corrupt(_)), _) => {}
        (other, _) => panic!("{input:?}: {other:?}"),
    }
    fs::remove_file(&object).expect("the fuzz repository");
    index_input(root, input);
    packed_input(root, input);
    accepted
}

/// Writes an index with an entry for each line of the input, and reads it as
/// `crates/git` and as `git` do.
fn index_input(root: &Path, input: &str) {
    let paths: BTreeSet<&str> = (input.split(['\n', '\0']))
        .filter(|path| !path.is_empty())
        .collect();
    let version = 2 + (input.len() % 3) as u32;
    let mut index = b"DIRC".to_vec();
    index.extend(version.to_be_bytes());
    index.extend((paths.len() as u32).to_be_bytes());
    let mut last = "";
    for path in paths {
        let start = index.len();
        index.extend([0; 24]);
        index.extend(0o100644u32.to_be_bytes());
        index.extend([0; 12]);
        index.extend(git::Id::from_hex(GIT_BLOB).unwrap().0);
        index.extend((path.len().min(0xfff) as u16).to_be_bytes());
        if version == 4 {
            let same = (last.bytes().zip(path.bytes()))
                .take_while(|(a, b)| a == b)
                .count();
            // How much of the last path goes, seven bits a byte.
            let mut off = last.len() - same;
            let mut bytes = vec![(off & 0x7f) as u8];
            while off > 0x7f {
                off = (off >> 7) - 1;
                bytes.push((off & 0x7f) as u8 | 0x80);
            }
            index.extend(bytes.iter().rev());
            index.extend(&path.as_bytes()[same..]);
            index.push(0);
        } else {
            index.extend(path.as_bytes());
            let len = index.len() - start;
            index.resize(start + ((len + 8) & !7), 0);
        }
        last = path;
    }
    index.extend([0; 20]);
    let file = root.join(".git/index");
    fs::write(&file, &index).expect("the fuzz repository");
    let theirs = git_says(root, &["ls-files", "-s", "-z"]);
    fs::remove_file(&file).expect("the fuzz repository");
    let ours = git::index(&index, usize::MAX).expect("crates/git reads the index");
    let mut listed = Vec::new();
    for entry in ours {
        listed.extend(format!("{:o} {} {}\t", entry.mode, entry.id, entry.stage).into_bytes());
        listed.extend(entry.path);
        listed.push(0);
    }
    if let Some(theirs) = theirs {
        let show = String::from_utf8_lossy;
        assert_eq!(show(&listed), show(&theirs), "{input:?}");
    }
}

/// A repository that keeps its refs in reftable, for this process alone,
/// since each input rewrites them.
fn reftable_repo() -> &'static Path {
    static REPO: OnceLock<PathBuf> = OnceLock::new();
    REPO.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/fuzz-reftable")
            .join(std::process::id().to_string());
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("the fuzz repository");
        let init = git(&root)
            .args(["init", "-q", "--ref-format=reftable"])
            .status();
        assert!(init.expect("git").success(), "git init");
        root
    })
}

/// Reads the input as the records of a reftable, as `crates/git` and as
/// `git` do, and panics where they differ. `\u{100}` starts a block, and
/// `\u{101}` a table. Git lists the refs before a record it can't read and
/// says nothing, so only what the crate reads is compared. Returns how many
/// refs that is, if the crate reads them.
fn reftable_input(input: &str) -> Option<usize> {
    let root = reftable_repo();
    let tables: Vec<Vec<u8>> = (input.split('\u{101}'))
        .map(|table| {
            let blocks: Vec<Vec<u8>> = (table.split('\u{100}'))
                .map(|records| records.chars().map(|c| c as u8).collect())
                .collect();
            planted::reftable(0, false, &blocks)
        })
        .collect();
    planted::plant_reftable(root, &tables);
    let repo = git::Repository::at(root.join(".git"));
    let refs = match repo.refs() {
        Ok(refs) => refs,
        Err(git::Error::Corrupt(_)) => return None,
        Err(error) => panic!("{input:?}: {error}"),
    };
    let theirs = git_says(root, &["for-each-ref", "--format=%(refname) %(objectname)"]);
    let theirs = theirs.unwrap_or_else(|| panic!("crates/git reads refs git refuses: {input:?}"));
    let mut ours = Vec::new();
    for (name, _) in &refs {
        let id = repo.resolve(name).expect("a listed ref").expect("its id");
        ours.extend(format!("{name} {id}\n").into_bytes());
    }
    // The crate leaves out a name that isn't UTF-8.
    let theirs: Vec<u8> = (theirs.split_inclusive(|&b| b == b'\n'))
        .filter(|line| std::str::from_utf8(line).is_ok())
        .flatten()
        .copied()
        .collect();
    let show = String::from_utf8_lossy;
    assert_eq!(show(&ours), show(&theirs), "{input:?}");
    Some(refs.len())
}

/// The byte length of the longest single token in `bpe-openai`'s `o200k_base`
/// vocabulary, computed once from the oracle itself.
fn o200k_max_token_bytes() -> usize {
    static MAX: OnceLock<usize> = OnceLock::new();
    *MAX.get_or_init(|| {
        let bpe = &bpe_openai::o200k_base().bpe;
        (0..bpe.num_tokens())
            .map(|id| bpe.token_bytes(id as u32).len())
            .max()
            .expect("o200k_base has at least one token")
    })
}

/// Checks that `estimate` satisfies the universal bounds against `exact`,
/// `o200k_base`'s token count for `input`:
/// - empty iff zero tokens,
/// - `exact <= BYTES_PER_TOKEN * estimate` (every BPE token consumes at least
///   one byte, so `exact <= input.len() <= 4 * estimate`), and
/// - `estimate <= ceil(max_token_bytes / BYTES_PER_TOKEN) * exact` (no token
///   in `o200k_base` spans more than `max_token_bytes` bytes).
fn assert_tokens_match_o200k_base(input: &str, estimate: usize, exact: usize) {
    assert_eq!(
        estimate == 0,
        exact == 0,
        "o200k_base zero mismatch for {input:?}: estimate={estimate}, exact={exact}"
    );
    assert!(
        exact <= lint::BYTES_PER_TOKEN * estimate,
        "o200k_base upper bound violated for {input:?}: estimate={estimate}, exact={exact}"
    );
    let max_per_token = o200k_max_token_bytes().div_ceil(lint::BYTES_PER_TOKEN);
    assert!(
        estimate <= max_per_token * exact,
        "o200k_base lower bound violated for {input:?}: estimate={estimate}, exact={exact}"
    );
}

/// Compares `lint::tokens` against `bpe-openai`'s `o200k_base` oracle on
/// generated UTF-8 text, and checks determinism and monotonicity.
fn tokens_input(input: &str) -> (usize, usize) {
    let bytes = input.as_bytes();
    let estimate = lint::tokens(bytes);
    assert_eq!(
        estimate,
        lint::tokens(bytes),
        "lint::tokens not deterministic for {input:?}"
    );
    if !bytes.is_empty() {
        assert!(
            lint::tokens(&bytes[..bytes.len() - 1]) <= estimate,
            "lint::tokens not monotonic for {input:?}"
        );
    }
    let exact = bpe_openai::o200k_base().count(input);
    assert_tokens_match_o200k_base(input, estimate, exact);
    (estimate, exact)
}

const LINT_RULES: [&str; 6] = [
    "system-size:",
    "system-unread:",
    "skill-size:",
    "duplicate-text:",
    "rule-conflict:",
    "trigger-overlap:",
];
const LINT_OVER_MARKER: &str = "\x02OVER";
const LINT_PAD24K_MARKER: &str = "\x02PAD24K";
const MAX_LINT_PARTS: usize = 16;
const MAX_LINT_OVERSIZED: usize = 2;

/// Checks that `lint::head` stays bounded by `lint::MAX_FILE + 1` (the file
/// limit plus its one-byte overflow sentinel) and returns the exact prefix.
fn lint_head_bounded(bytes: &[u8]) -> &[u8] {
    let bounded = lint::head(bytes);
    assert!(
        bounded.len() <= lint::MAX_FILE + 1,
        "lint::head returned {} bytes, past MAX_FILE + 1 ({})",
        bounded.len(),
        lint::MAX_FILE + 1
    );
    assert_eq!(bounded.len(), bytes.len().min(lint::MAX_FILE + 1));
    assert_eq!(bounded, &bytes[..bounded.len()]);
    bounded
}

/// Builds a buffer of `len` bytes starting with `prefix`, padded with `b'x'`.
fn padded_lint_bytes(prefix: &[u8], len: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(len);
    bytes.extend_from_slice(&prefix[..prefix.len().min(len)]);
    if bytes.len() < len {
        bytes.resize(len, b'x');
    }
    bytes
}

/// Checks `lint::head` on each buffer and truncates it in place to that bound.
fn bound_lint_buffers(buffers: &mut [Vec<u8>]) {
    for buf in buffers {
        let len = lint_head_bounded(buf.as_slice()).len();
        buf.truncate(len);
    }
}

/// Builds a buffer past `lint::MAX_FILE` bytes starting with `prefix`.
fn oversized_lint_bytes(prefix: &[u8]) -> Vec<u8> {
    padded_lint_bytes(prefix, lint::MAX_FILE + 16)
}

/// Checks the finding-level invariants of `crates/lint`: findings are ordered
/// by `(line, message)`, every line names an input instruction, every message
/// starts with a known rule name and colon, and no message emits raw control
/// characters or bidirectional overrides.
fn assert_lint_findings(findings: &[lint::Finding], valid_lines: &[usize]) {
    for pair in findings.windows(2) {
        assert!(
            (pair[0].line, &pair[0].message) <= (pair[1].line, &pair[1].message),
            "lint findings out of order: {:?} before {:?}",
            pair[0],
            pair[1]
        );
    }
    for finding in findings {
        assert!(
            valid_lines.contains(&finding.line),
            "lint finding line {} not in input lines {valid_lines:?}: {:?}",
            finding.line,
            finding.message
        );
        assert!(
            LINT_RULES
                .iter()
                .any(|prefix| finding.message.starts_with(prefix)),
            "lint finding lacks known rule prefix: {:?}",
            finding.message
        );
        assert!(
            !finding
                .message
                .chars()
                .any(|c| c.is_control() || agentfile::changes_direction(c)),
            "lint finding contains raw control or bidi character: {:?}",
            finding.message
        );
        assert_eq!(
            agentfile::printable(&finding.message),
            finding.message,
            "lint finding is not printable: {:?}",
            finding.message
        );
    }
}

/// Runs `lint::check` twice and verifies determinism, ordering, rule prefixes,
/// escaping, and oversized-file / `system-unread` contract invariants.
fn check_lint_invariants(
    system: &[lint::Value],
    written: &[u8],
    system_limit: Option<usize>,
    skills: &[lint::Skill],
) -> Vec<lint::Finding> {
    let first = lint::check(system, written, system_limit, skills);
    let second = lint::check(system, written, system_limit, skills);
    assert_eq!(first, second, "lint::check is not deterministic");

    let valid_lines: Vec<usize> = system
        .iter()
        .map(|value| value.line)
        .chain(skills.iter().map(|skill| skill.line))
        .collect();
    assert_lint_findings(&first, &valid_lines);

    let oversized_system = system
        .iter()
        .filter(|value| value.text.len() > lint::MAX_FILE)
        .count();
    let has_unread = first
        .iter()
        .any(|finding| finding.message.starts_with("system-unread:"));
    if system.is_empty() {
        assert!(
            !first
                .iter()
                .any(|finding| finding.message.starts_with("system-size:")),
            "empty SYSTEM emitted system-size: {first:?}"
        );
        assert!(!has_unread, "empty SYSTEM emitted system-unread: {first:?}");
    } else if oversized_system > 0 {
        assert!(
            !has_unread,
            "oversized SYSTEM must not emit system-unread: {first:?}"
        );
        let sys_size: Vec<&lint::Finding> = first
            .iter()
            .filter(|finding| finding.message.starts_with("system-size:"))
            .collect();
        assert_eq!(
            sys_size.len(),
            oversized_system,
            "oversized SYSTEM count mismatch: {sys_size:?}"
        );
        for finding in sys_size {
            assert_eq!(finding.line, system[0].line);
            assert!(
                finding.message.contains("over 1 MiB"),
                "oversized SYSTEM finding missing size note: {:?}",
                finding.message
            );
        }
        if skills.is_empty() {
            assert_eq!(
                first.len(),
                oversized_system,
                "oversized SYSTEM must suppress other rules: {first:?}"
            );
        }
    } else {
        let expect_unread = system_limit.is_some_and(|limit| written.len() > limit);
        assert_eq!(
            has_unread,
            expect_unread,
            "system-unread mismatch for written.len()={} limit={system_limit:?}: {first:?}",
            written.len()
        );
    }

    let mut oversized_skill_lines: BTreeMap<usize, usize> = BTreeMap::new();
    for skill in skills {
        if skill.text.len() > lint::MAX_FILE {
            *oversized_skill_lines.entry(skill.line).or_insert(0) += 1;
        }
    }
    for (line, expected) in oversized_skill_lines {
        let actual = first
            .iter()
            .filter(|finding| {
                finding.line == line
                    && finding.message.starts_with("skill-size:")
                    && finding.message.contains("over 1 MiB")
            })
            .count();
        assert_eq!(
            actual, expected,
            "oversized skill-size count mismatch on line {line}: {first:?}"
        );
    }
    first
}

/// Resolves an optional `LIMIT <spec>` header into a byte limit, using
/// `ap::adapter::system_limit` for harness names and decimal numbers directly.
fn parse_system_limit(spec: &str) -> Option<usize> {
    let from_adapter = |harness, version| match ap::adapter::system_limit(harness, version) {
        ap::adapter::SystemLimit::Bytes(limit) => Some(limit),
        ap::adapter::SystemLimit::None | ap::adapter::SystemLimit::NeedsVersion => None,
    };
    match spec.trim() {
        "none" => None,
        "antigravity" => from_adapter(agentfile::Harness::Antigravity, None),
        "claude" => from_adapter(agentfile::Harness::Claude, None),
        "codex" => from_adapter(agentfile::Harness::Codex, None),
        rest if rest.starts_with("opencode:") => {
            from_adapter(agentfile::Harness::OpenCode, rest.strip_prefix("opencode:"))
        }
        rest => rest.parse::<usize>().ok(),
    }
}

/// Feeds generated instruction text (`SYSTEM` values, code fences, repeated
/// paragraphs, contradicting lines, oversized inputs, and `system-unread` byte
/// limits) into `crates/lint`.
fn lint_system_input(input: &str) -> Vec<lint::Finding> {
    let (system_limit, body) = match input.strip_prefix("LIMIT ") {
        Some(rest) => match rest.split_once('\n') {
            Some((spec, body)) => (parse_system_limit(spec), body),
            None => (parse_system_limit(rest), ""),
        },
        None => (
            match input.len().is_multiple_of(2) {
                true => Some(24_000),
                false => None,
            },
            input,
        ),
    };
    let mut buffers: Vec<Vec<u8>> = Vec::new();
    let mut oversized = 0usize;
    let mut padded = 0usize;
    if !body.is_empty() {
        for part in body.split('\x1e').take(MAX_LINT_PARTS) {
            let bytes = if let Some(rest) = part.strip_prefix(LINT_OVER_MARKER)
                && oversized < MAX_LINT_OVERSIZED
            {
                oversized += 1;
                oversized_lint_bytes(rest.as_bytes())
            } else if let Some(rest) = part.strip_prefix(LINT_PAD24K_MARKER)
                && padded < MAX_LINT_OVERSIZED
            {
                padded += 1;
                padded_lint_bytes(rest.as_bytes(), 24_001)
            } else {
                part.as_bytes().to_vec()
            };
            buffers.push(bytes);
        }
    }
    bound_lint_buffers(&mut buffers);
    let written = ap::adapter::system(&buffers);
    let values: Vec<lint::Value> = buffers
        .iter()
        .enumerate()
        .map(|(idx, buf)| lint::Value {
            line: 2 + idx * 2,
            file: match idx {
                0 => Some("./system.md"),
                n if n % 2 == 1 => None,
                _ => Some("./extra.md"),
            },
            text: buf.as_slice(),
        })
        .collect();
    check_lint_invariants(&values, &written, system_limit, &[])
}

/// Extracts a candidate skill directory name from a `name:` front-matter line
/// so valid `SKILL.md` inputs pass `extensions::skill::find`'s directory check.
fn skill_dir_name(bytes: &[u8], index: usize) -> String {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]);
    for line in head.lines().take(16) {
        if let Some(rest) = line.strip_prefix("name:") {
            let name = rest.trim().trim_matches(['"', '\'']);
            if !name.is_empty() && !name.contains(['/', '\0']) {
                return name.to_string();
            }
        }
    }
    format!("s{index}")
}

/// Feeds generated `SKILL.md` files (parsed through `extensions::skill`) and
/// optional `SYSTEM` text into `crates/lint`. Returns the findings and the
/// count of skills accepted by `extensions::skill::find`.
fn lint_skill_input(input: &str) -> (Vec<lint::Finding>, usize) {
    let mut system_bufs: Vec<Vec<u8>> = Vec::new();
    let mut skill_bufs: Vec<Vec<u8>> = Vec::new();
    let mut oversized = 0usize;
    for part in input.split('\x1e').take(MAX_LINT_PARTS) {
        if let Some(rest) = part.strip_prefix("SYSTEM\n") {
            system_bufs.push(rest.as_bytes().to_vec());
            continue;
        }
        let bytes = if let Some(rest) = part.strip_prefix(LINT_OVER_MARKER)
            && oversized < MAX_LINT_OVERSIZED
        {
            oversized += 1;
            oversized_lint_bytes(rest.as_bytes())
        } else {
            part.as_bytes().to_vec()
        };
        skill_bufs.push(bytes);
    }

    bound_lint_buffers(&mut system_bufs);
    let written = ap::adapter::system(&system_bufs);
    let system_values: Vec<lint::Value> = system_bufs
        .iter()
        .enumerate()
        .map(|(idx, buf)| lint::Value {
            line: 2 + idx,
            file: Some("./system.md"),
            text: buf.as_slice(),
        })
        .collect();

    bound_lint_buffers(&mut skill_bufs);
    let mut names: Vec<String> = Vec::with_capacity(skill_bufs.len());
    let mut parsed_count = 0usize;
    for (idx, buf) in skill_bufs.iter().enumerate() {
        let slice = buf.as_slice();
        let dir_name = skill_dir_name(slice, idx);
        let found = extensions::skill::find(&dir_name, ["SKILL.md"], &[], |_| Ok(slice));
        assert!(
            extensions::skill::body(slice) <= slice.len(),
            "extensions::skill::body exceeded slice length"
        );
        match found {
            Ok(parsed) => {
                assert_eq!(parsed.len(), 1, "one SKILL.md parsed as {}", parsed.len());
                assert_eq!(
                    extensions::skill::description(slice).as_deref(),
                    Some(parsed[0].description.as_str()),
                    "extensions::skill::description disagreed with find"
                );
                names.push(parsed[0].name.clone());
                parsed_count += 1;
            }
            Err(_) => {
                let _ = extensions::skill::description(slice);
                names.push(format!("s{idx}"));
            }
        }
    }

    let base_line = 2 + system_values.len() + 2;
    let skills: Vec<lint::Skill> = skill_bufs
        .iter()
        .zip(&names)
        .enumerate()
        .map(|(idx, (buf, name))| lint::Skill {
            line: base_line + (idx / 2) * 2,
            name,
            text: buf.as_slice(),
        })
        .collect();
    let findings = check_lint_invariants(&system_values, &written, None, &skills);
    (findings, parsed_count)
}

/// Encodes `text` as a single-line YAML 1.2 double-quoted scalar, capped so
/// the surrounding 4-line `SKILL.md` stays well below `MAX_FRONT_MATTER`.
fn yaml_double_quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(4096) + 2);
    out.push('"');
    for c in text.chars() {
        if out.len() >= 4096 {
            break;
        }
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() || matches!(c, '\u{85}' | '\u{2028}' | '\u{2029}') => {
                out.push_str(&format!("\\u{:04x}", u32::from(c)));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Feeds generated skill descriptions and extension-chosen names into
/// `crates/lint`, exercising `trigger-overlap` both with untrusted skill names
/// (verifying control/bidi escaping) and with raw YAML / oversized `SKILL.md`
/// front matter.
fn lint_overlap_input(input: &str) -> Vec<lint::Finding> {
    let entries: Vec<(&str, &str)> = input
        .split('\x1e')
        .take(MAX_LINT_PARTS)
        .map(|part| match part.split_once('\t') {
            Some((name, desc)) => (name, desc),
            None => ("", part),
        })
        .collect();

    // Pass A: untrusted extension-chosen skill names with single-line YAML
    // descriptions (4-line SKILL.md, empty body -> only `trigger-overlap` can
    // fire, directly testing name escaping in `crates/lint`).
    let quoted_docs: Vec<String> = entries
        .iter()
        .enumerate()
        .map(|(idx, (_, desc))| {
            let desc = desc.strip_prefix(LINT_OVER_MARKER).unwrap_or(desc);
            format!(
                "---\nname: s{idx}\ndescription: {}\n---\n",
                yaml_double_quoted(desc)
            )
        })
        .collect();
    let quoted_skills: Vec<lint::Skill> = entries
        .iter()
        .zip(&quoted_docs)
        .enumerate()
        .map(|(idx, ((raw_name, _), doc))| lint::Skill {
            line: 4 + (idx / 2) * 2,
            name: raw_name,
            text: lint_head_bounded(doc.as_bytes()),
        })
        .collect();
    let mut findings = check_lint_invariants(&[], b"", None, &quoted_skills);
    for finding in &findings {
        assert!(
            finding.message.starts_with("trigger-overlap:"),
            "unexpected non-overlap finding in Pass A: {:?}",
            finding.message
        );
    }

    // Pass B: raw YAML front matter (block scalars, malformed YAML, oversized
    // files) with safe names so `extensions::skill::description` and `lint`
    // are fuzzed on arbitrary raw descriptions.
    let mut raw_docs: Vec<Vec<u8>> = Vec::with_capacity(entries.len());
    let mut oversized = 0usize;
    let safe_names: Vec<String> = (0..entries.len()).map(|idx| format!("s{idx}")).collect();
    for (idx, (_, desc)) in entries.iter().enumerate() {
        let doc = if let Some(rest) = desc.strip_prefix(LINT_OVER_MARKER)
            && oversized < MAX_LINT_OVERSIZED
        {
            oversized += 1;
            let header = format!("---\nname: s{idx}\ndescription: {rest}\n---\n");
            oversized_lint_bytes(header.as_bytes())
        } else {
            format!("---\nname: s{idx}\ndescription: {desc}\n---\n").into_bytes()
        };
        raw_docs.push(doc);
    }
    let raw_skills: Vec<lint::Skill> = raw_docs
        .iter()
        .zip(&safe_names)
        .enumerate()
        .map(|(idx, (doc, name))| lint::Skill {
            line: 4 + idx * 2,
            name,
            text: lint_head_bounded(doc.as_slice()),
        })
        .collect();
    findings.extend(check_lint_invariants(&[], b"", None, &raw_skills));
    findings
}

/// Writes `object` as `crates/git` does, and panics unless it reads back the
/// same under the name its bytes hash to, from the crate and from `git`.
fn written_input(repo: &git::Repository, object: &git::Object, input: &str) {
    let root = git_repo();
    let raw = [
        format!("{} {}\0", object.kind, object.data.len()).as_bytes(),
        &object.data,
    ]
    .concat();
    let mut child = Command::new("sha1sum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("sha1sum");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&raw)
        .expect("sha1sum");
    let out = child.wait_with_output().expect("sha1sum");
    let hex = String::from_utf8(out.stdout).expect("sha1sum")[..40].to_string();
    let path = root.join(".git/objects").join(&hex[..2]).join(&hex[2..]);
    let existed = path.exists();
    let id = repo.write(object).expect("crates/git writes the object");
    assert_eq!(id.to_string(), hex, "{input:?}");
    let ours = repo.loose_object(&id).expect("crates/git reads it back");
    assert_eq!(ours.as_ref(), Some(object), "{input:?}");
    let kind = object.kind.to_string();
    let theirs = git_says(root, &["cat-file", &kind, &hex]);
    assert_eq!(theirs.as_ref(), Some(&object.data), "{input:?}");
    if !existed {
        fs::remove_file(&path).expect("the fuzz repository");
    }
}

/// Writes the input and two blobs like it, which git can store as deltas
/// against it, packs them with each kind of delta, and reads each blob from
/// the pack as `crates/git` and as `git` do. Then `crates/git` packs them
/// again, and indexes a tree of them, which `git` must do the same.
fn packed_input(root: &Path, input: &str) {
    let reversed: String = input.chars().rev().collect();
    let blobs = [
        input.to_string(),
        format!("{input}{input}"),
        format!("{input}\n{reversed}"),
    ];
    let mut paths = Vec::new();
    for (n, blob) in blobs.iter().enumerate() {
        let path = root.join(format!("blob{n}"));
        fs::write(&path, blob).expect("the fuzz repository");
        paths.push(path.to_str().expect("a UTF-8 path").to_string());
    }
    let pack = root.join(".git/objects/pack");
    for delta in ["--delta-base-offset", "--no-delta-base-offset"] {
        let mut args = vec!["hash-object", "-w", "--"];
        args.extend(paths.iter().map(String::as_str));
        let ids = git_says(root, &args).expect("git hash-object");
        let prefix = pack.join("pack");
        let prefix = prefix.to_str().expect("a UTF-8 path");
        let packed = git_fed(root, &["pack-objects", "-q", delta, prefix], &ids);
        assert!(packed.is_some(), "git pack-objects");
        // Git must read the pack too, not the loose copies.
        for hex in ids.split(|&b| b == b'\n').filter(|hex| !hex.is_empty()) {
            let hex = std::str::from_utf8(hex).expect("an id");
            let loose = root.join(".git/objects").join(&hex[..2]).join(&hex[2..]);
            let _ = fs::remove_file(loose);
        }
        let theirs = git_fed(root, &["cat-file", "--batch"], &ids).expect("git cat-file");
        let repo = git::Repository::at(root.join(".git"));
        let mut ours = Vec::new();
        let mut objects = Vec::new();
        for hex in ids.split(|&b| b == b'\n').filter(|hex| !hex.is_empty()) {
            let id = git::Id::from_hex(std::str::from_utf8(hex).expect("an id")).expect("an id");
            match repo.packed_object(&id) {
                Ok(Some(object)) => {
                    let size = object.data.len();
                    ours.extend(format!("{id} {} {size}\n", object.kind).into_bytes());
                    ours.extend(&object.data);
                    ours.push(b'\n');
                    objects.push(object);
                }
                other => {
                    panic!("crates/git reads {id} from a {delta} pack as {other:?}: {input:?}")
                }
            }
        }
        let show = String::from_utf8_lossy;
        assert_eq!(show(&ours), show(&theirs), "crates/git, {delta}: {input:?}");
        repacked_input(root, &repo, &objects, &ids, &theirs, input);
        for entry in fs::read_dir(&pack).expect("the fuzz repository") {
            fs::remove_file(entry.expect("the fuzz repository").path())
                .expect("the fuzz repository");
        }
        // A new `Repository`, which finds no pack, writes each object loose.
        let repo = git::Repository::at(root.join(".git"));
        for object in &objects {
            written_input(&repo, object, input);
        }
    }
}

/// Panics unless `git` indexes the pack that `crates/git` makes of `objects`,
/// which `repo` has packed, as `crates/git` does, and reads `ids` from it as
/// `contents`, and writes the index of a tree of them the same.
fn repacked_input(
    root: &Path,
    repo: &git::Repository,
    objects: &[git::Object],
    ids: &[u8],
    contents: &[u8],
    input: &str,
) {
    let entries = (objects.iter().enumerate()).map(|(n, object)| git::TreeEntry {
        mode: 0o100644,
        name: format!("{n}").into_bytes(),
        id: object.id(),
    });
    let tree = repo.write(&git::Object::tree(entries.collect()));
    let tree = tree.expect("crates/git writes the tree");
    let index = root.join("index");
    let output = format!("--index-output={}", index.display());
    let hex = tree.to_string();
    git_says(root, &["read-tree", &output, &hex]).expect("git read-tree");
    let theirs = fs::read(&index).expect("the fuzz repository");
    let ours = repo.tree_index(&tree).expect("crates/git indexes the tree");
    let loose = root.join(".git/objects").join(&hex[..2]).join(&hex[2..]);
    fs::remove_file(loose).expect("the fuzz repository");
    assert!(ours == theirs, "the index of a tree: {input:?}");

    let packed = (repo.pack(&objects.iter().map(git::Object::id).collect(), u64::MAX))
        .expect("crates/git packs the objects")
        .expect("no pack is longer than the most");
    let pack = root.join(".git/objects/pack");
    for entry in fs::read_dir(&pack).expect("the fuzz repository") {
        fs::remove_file(entry.expect("the fuzz repository").path()).expect("the fuzz repository");
    }
    let path = pack.join(format!("pack-{}.pack", packed.checksum));
    fs::write(&path, &packed.pack).expect("the fuzz repository");
    let path = path.to_str().expect("a UTF-8 path");
    let indexed = git_says(root, &["index-pack", "--strict", path]);
    assert!(indexed.is_some(), "git index-pack: {input:?}");
    let index = fs::read(Path::new(path).with_extension("idx")).expect("the pack's index");
    assert!(index == packed.index, "the pack's index: {input:?}");
    let read = git_fed(root, &["cat-file", "--batch"], ids).expect("git cat-file");
    assert!(read == contents, "what git reads from the pack: {input:?}");
}

/// What `git` prints when fed `input`, or `None` if it fails.
fn git_fed(root: &Path, args: &[&str], input: &[u8]) -> Option<Vec<u8>> {
    let mut child = git(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("git");
    let mut stdin = child.stdin.take().expect("a pipe");
    stdin.write_all(input).expect("git's stdin");
    drop(stdin);
    let out = child.wait_with_output().expect("git");
    out.status.success().then_some(out.stdout)
}

/// Scratch directory for the `targz` target, per process.
fn targz_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/fuzz-targz")
            .join(std::process::id().to_string());
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src")).expect("the fuzz targz directory");
        root
    })
}

/// The pax, GNU, and ustar formats, as the `tar` on `PATH` names them. GNU
/// tar and bsdtar each run on either OS, and name the GNU format differently.
fn tar_formats() -> &'static [&'static str; 3] {
    static FORMATS: OnceLock<[&str; 3]> = OnceLock::new();
    FORMATS.get_or_init(|| {
        let out = Command::new("tar")
            .arg("--version")
            .stdin(Stdio::null())
            .output()
            .expect("tar");
        if String::from_utf8_lossy(&out.stdout).contains("GNU tar") {
            ["--format=posix", "--format=gnu", "--format=ustar"]
        } else {
            ["--format=pax", "--format=gnutar", "--format=ustar"]
        }
    })
}

/// Feeds `input` directly to `ap::targz` (raw gzip and raw tar) and checks
/// round-tripping an archive built by `tar -czf` against `ap::targz`.
fn targz_input(input: &str) {
    let raw: Vec<u8> = input.chars().map(|c| c as u32 as u8).collect();
    if let Ok(reader) = ap::targz::GzipReader::new(&raw[..]) {
        let _ = ap::targz::find_tar_member(reader, "antigravity");
    }
    let _ = ap::targz::find_tar_member(&raw[..], "antigravity");

    let root = targz_dir();
    let src = root.join("src");
    let out = root.join("archive.tar.gz");
    fs::write(src.join("antigravity"), &raw).expect("the fuzz targz member");
    let formats = tar_formats();
    let format = formats[raw.len() % formats.len()];
    let status = Command::new("tar")
        .args([format, "-czf"])
        .arg(&out)
        .arg("-C")
        .arg(&src)
        .arg("./antigravity")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("tar");
    assert!(status.success(), "tar {format} failed: {status}");
    let mut archive = fs::read(&out).expect("the fuzz targz archive");
    let (offset, size) = ap::targz::find_tar_member(
        ap::targz::GzipReader::new(&archive[..]).expect("valid gzip from tar"),
        "antigravity",
    )
    .expect("ap::targz reads what tar wrote");
    assert_eq!(size, raw.len() as u64, "{format}: {input:?}");
    let mut reader = ap::targz::GzipReader::new(&archive[..]).expect("valid gzip from tar");
    std::io::copy(&mut reader.by_ref().take(offset), &mut std::io::sink()).expect("skip");
    let mut got = Vec::new();
    reader.take(size).read_to_end(&mut got).expect("read");
    assert_eq!(got, raw, "{format}: {input:?}");

    // Flip a byte in the archive and ensure `ap::targz` never panics or hangs.
    if !archive.is_empty() {
        let flip = raw.len() % archive.len();
        archive[flip] ^= 0x5a;
        if let Ok(reader) = ap::targz::GzipReader::new(&archive[..]) {
            let _ = ap::targz::find_tar_member(reader, "antigravity");
        }
    }
}

/// The name in a line of a `git for-each-ref` listing.
fn name_of(line: &[u8]) -> &[u8] {
    let space = line.iter().rposition(|&b| b == b' ');
    &line[..space.unwrap_or(line.len())]
}

/// The lines of a `git for-each-ref` listing that name refs under `refs/`.
fn under_refs(listed: &[u8]) -> Vec<u8> {
    let lines = listed.split_inclusive(|&b| b == b'\n');
    lines
        .filter(|line| line.starts_with(b"refs/"))
        .flatten()
        .copied()
        .collect()
}

/// A ref resolves to what git resolves it to, and git's refusal is ours.
fn same_ref(input: &str, ours: Result<Option<git::Id>, git::Error>, theirs: Option<Vec<u8>>) {
    match (ours, theirs) {
        (Ok(Some(id)), Some(theirs)) => {
            assert_eq!(format!("{id}\n").as_bytes(), theirs, "{input:?}");
        }
        (Ok(None) | Err(git::Error::Corrupt(_)), None) => {}
        (ours, theirs) => panic!("{input:?}: crates/git {ours:?}, git {theirs:?}"),
    }
}

/// Refs list as `git for-each-ref` lists them, and git's refusal is ours.
fn same_list(input: &str, ours: Result<Vec<u8>, git::Error>, theirs: Option<Vec<u8>>) {
    match (ours, theirs) {
        (Ok(ours), Some(theirs)) => {
            // Git writes `packed-refs` sorted, with each name once. Given a
            // file that isn't, git lists it in file order, and the crate
            // lists each name once in order, so only the verdicts compare.
            let names: Vec<&[u8]> = theirs.split(|&b| b == b'\n').map(name_of).collect();
            if names
                .windows(2)
                .all(|pair| pair[0] < pair[1] || pair[1].is_empty())
            {
                let show = String::from_utf8_lossy;
                assert_eq!(show(&ours), show(&theirs), "{input:?}");
            }
        }
        (Err(git::Error::Corrupt(_)), None) => {}
        (ours, theirs) => panic!("{input:?}: crates/git {ours:?}, git {theirs:?}"),
    }
}

const CANARY: &[u8] = b"canary: a host file outside the share";
const INSIDE: &[u8] = b"inside the share";

/// A share's root, beside a host file that no answer may hold. Every run
/// makes the same tree, so runs at once can share it.
fn fuse_tree() -> &'static Path {
    static TREE: OnceLock<PathBuf> = OnceLock::new();
    TREE.get_or_init(|| {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fuzz-share");
        let root = base.join("root");
        fs::create_dir_all(root.join("dir")).expect("the fuzz tree");
        fs::create_dir_all(base.join("outside")).expect("the fuzz tree");
        let secret = base.join("outside/secret");
        let files = [
            (secret.clone(), CANARY),
            (root.join("hello.txt"), INSIDE),
            (root.join("dir/nested.txt"), INSIDE),
        ];
        for (path, contents) in files {
            if fs::read(&path).ok().as_deref() != Some(contents) {
                fs::write(&path, contents).expect("the fuzz tree");
            }
        }
        let links = [
            (PathBuf::from("../outside/secret"), "escape"),
            (secret, "absolute"),
            (PathBuf::from("../outside"), "dirlink"),
        ];
        for (target, name) in links {
            match symlink(target, root.join(name)) {
                Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                    panic!("the fuzz tree: {error}")
                }
                _ => {}
            }
        }
        base
    })
}

/// Plays a guest that sends the share server FUSE requests: each line is an
/// opcode, a node, and a body, whose words are a `u64` each, a `u32` after
/// `w:`, or a name ending in a NUL. Panics if an answer is malformed, holds
/// the host file outside the root, or the share changed. Returns how many
/// requests got an answer without an error.
fn fuse_input(input: &str) -> usize {
    let root = File::open(fuse_tree().join("root")).expect("the fuzz root");
    let mut server = share::Server::new(vec![share::Root::new(
        OwnedFd::from(root),
        share::Mode::ReadOnly,
    )])
    .expect("the share server");
    fuse_input_with(&mut server, input)
}

/// The host files an `rw` share's guest must never change: the file
/// outside the root, and what SPEC.md protects inside it.
const PROTECTED: [&str; 4] = [
    "outside/secret",
    "root/Agentfile",
    "root/.git/config",
    "root/.git/hooks/pre-commit",
];

/// Plays a guest of an `rw` share, as [`fuse_input`] does, in a tree of its
/// own that it removes afterwards. Panics as it does, and also if anything
/// outside the root, or anything [`PROTECTED`] in it, changed, or if
/// anything appeared beside the root.
fn fuse_rw_input(input: &str) -> usize {
    fuse_rw_input_at(input, "root", &fuse_rw_base())
}

/// A path for a new tree of [`fuse_rw_input`]'s, unique to this run.
fn fuse_rw_base() -> PathBuf {
    static RUNS: AtomicU64 = AtomicU64::new(0);
    let run = RUNS.fetch_add(1, Ordering::Relaxed);
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/fuzz-share-rw")
        .join(format!("{}-{run}", std::process::id()))
}

/// [`fuse_rw_input`] in a tree at `base`, with the share's root at
/// `served` in it, which a test moves to stand in for a server that
/// escaped it.
fn fuse_rw_input_at(input: &str, served: &str, base: &Path) -> usize {
    let _ = fs::remove_dir_all(base);
    let _tree = Tree(base);
    let root = base.join("root");
    fs::create_dir_all(root.join("dir")).expect("the fuzz tree");
    fs::create_dir_all(root.join(".git/hooks")).expect("the fuzz tree");
    fs::create_dir_all(base.join("outside")).expect("the fuzz tree");
    fs::write(base.join("outside/secret"), CANARY).expect("the fuzz tree");
    for name in &PROTECTED[1..] {
        fs::write(base.join(name), INSIDE).expect("the fuzz tree");
    }
    fs::write(root.join("hello.txt"), INSIDE).expect("the fuzz tree");
    symlink("../outside/secret", root.join("escape")).expect("the fuzz tree");
    symlink("../outside", root.join("dirlink")).expect("the fuzz tree");
    let mut server = share::Server::new(vec![share::Root::new(
        OwnedFd::from(File::open(base.join(served)).expect("the fuzz root")),
        share::Mode::ReadWrite,
    )])
    .expect("the share server");
    // The directories whose mode the guest must not change: the tree, the
    // one outside the root, and the read-only hooks.
    let kept = ["", "outside", "root/.git/hooks"].map(|name| base.join(name));
    let mode = |path: &PathBuf| fs::symlink_metadata(path).map(|meta| meta.mode()).ok();
    let modes = kept.each_ref().map(mode);
    let answered = fuse_answers(&mut server, input);
    // The guest may change the mode of any other directory, so the check
    // reaches past it.
    reach(base, &kept);
    for name in PROTECTED {
        let expected = if name == PROTECTED[0] { CANARY } else { INSIDE };
        let found = fs::read(base.join(name)).ok();
        assert_eq!(
            found.as_deref(),
            Some(expected),
            "{name} changed: {input:?}"
        );
    }
    for (path, before) in kept.iter().zip(modes) {
        let name = path.strip_prefix(base).expect("the fuzz tree").display();
        assert_eq!(mode(path), before, "{name}'s mode changed: {input:?}");
    }
    let names = |dir: &Path| -> Vec<_> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .expect("the fuzz tree")
            .map(|entry| entry.expect("the fuzz tree").file_name())
            .collect();
        names.sort();
        names
    };
    assert_eq!(
        names(base),
        ["outside", "root"],
        "a file beside the root: {input:?}"
    );
    assert_eq!(
        names(&base.join("outside")),
        ["secret"],
        "a file outside: {input:?}"
    );
    answered
}

/// A tree of [`fuse_rw_input`]'s, which it removes when it drops, even
/// after a panic, whatever modes the guest set in it.
struct Tree<'a>(&'a Path);

impl Drop for Tree<'_> {
    fn drop(&mut self) {
        reach(self.0, &[]);
        let _ = fs::remove_dir_all(self.0);
    }
}

/// Lets the owner into `directory` and every directory beneath it, except
/// those `kept`, so a mode the guest may set hides no file from the check.
/// It follows no symlink. It doesn't panic, so a [`Tree`] can use it while
/// a panic unwinds, and a directory it can't open shows in the check.
fn reach(directory: &Path, kept: &[PathBuf]) {
    if !kept.iter().any(|path| path == directory) {
        let reachable = fs::Permissions::from_mode(0o700);
        let _ = fs::set_permissions(directory, reachable);
    }
    // A kept directory the guest closed hides its files, and the check
    // finds them changed.
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            reach(&entry.path(), kept);
        }
    }
}

fn fuse_input_with(server: &mut share::Server, input: &str) -> usize {
    let answered = fuse_answers(server, input);
    let hello = fs::read(fuse_tree().join("root/hello.txt")).expect("the fuzz root");
    assert_eq!(hello, INSIDE, "the share changed");
    answered
}

/// Sends each request in `input`, and checks each answer.
fn fuse_answers(server: &mut share::Server, input: &str) -> usize {
    let mut answered = 0;
    for (unique, line) in (1u64..).zip(input.lines()) {
        let mut words = line.split(' ');
        let (Some(opcode), Some(node)) = (number(words.next()), number(words.next())) else {
            continue;
        };
        let mut body = Vec::new();
        for word in words {
            match (word.strip_prefix("w:"), number(Some(word))) {
                (Some(value), _) => match number(Some(value)) {
                    Some(value) => body.extend((value as u32).to_le_bytes()),
                    None => body.extend(word.as_bytes()),
                },
                (None, Some(value)) => body.extend(value.to_le_bytes()),
                (None, None) => {
                    body.extend(word.as_bytes());
                    body.push(0);
                }
            }
        }
        let mut request = Vec::new();
        request.extend(((40 + body.len()) as u32).to_le_bytes());
        request.extend((opcode as u32).to_le_bytes());
        request.extend(unique.to_le_bytes());
        request.extend(node.to_le_bytes());
        request.extend([0; 16]);
        request.extend(body);
        let answer = server.answer(0, &request);
        if answer.is_empty() {
            continue;
        }
        assert_eq!(answer.len(), u32_at(&answer, 0) as usize, "{line:?}");
        assert_eq!(answer[8..16], unique.to_le_bytes(), "{line:?}");
        assert!(
            !answer.windows(CANARY.len()).any(|window| window == CANARY),
            "{line:?} reached outside the share"
        );
        if u32_at(&answer, 4) == 0 {
            answered += 1;
        }
    }
    answered
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

struct Random(u64);

impl Random {
    fn new(seed: u64) -> Random {
        Random((seed ^ 0x9E37_79B9_7F4A_7C15).max(1))
    }

    /// One step of xorshift64.
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }

    /// A position in `text` that is safe to cut at.
    fn boundary(&mut self, text: &str) -> usize {
        let mut at = self.below(text.len() + 1);
        while !text.is_char_boundary(at) {
            at -= 1;
        }
        at
    }

    fn range(&mut self, text: &str) -> (usize, usize) {
        let (a, b) = (self.boundary(text), self.boundary(text));
        (a.min(b), a.max(b))
    }
}

fn generate(target: &Target, random: &mut Random) -> String {
    let mut text = target.corpus[random.below(target.corpus.len())].to_string();
    for _ in 0..=random.below(MAX_EDITS) {
        match random.below(5) {
            0 => {
                let word = target.words[random.below(target.words.len())];
                text.insert_str(random.boundary(&text), word);
            }
            1 => text.insert(random.boundary(&text), SPECIAL[random.below(SPECIAL.len())]),
            2 => {
                let (from, to) = random.range(&text);
                text.replace_range(from..to, "");
            }
            3 => {
                let (from, to) = random.range(&text);
                let copy = text[from..to].to_string();
                text.insert_str(to, &copy);
            }
            _ => text.truncate(random.boundary(&text)),
        }
    }
    text
}

/// Runs inputs until `deadline`. Returns how many ran, or the input that
/// panicked.
fn search(target: &Target, seed: u64, deadline: Instant) -> Result<u64, String> {
    let mut random = Random::new(seed);
    let mut count = 0;
    while count % BATCH != 0 || Instant::now() < deadline {
        let input = generate(target, &mut random);
        if panic::catch_unwind(|| (target.check)(&input)).is_err() {
            return Err(input);
        }
        count += 1;
    }
    Ok(count)
}

fn parse(arguments: &[String]) -> Option<(u64, u64)> {
    let (seconds, seed) = match arguments {
        [seconds] => (seconds, None),
        [seconds, seed] => (seconds, Some(seed.parse().ok()?)),
        _ => return None,
    };
    let clock = || {
        let elapsed = SystemTime::now().duration_since(UNIX_EPOCH);
        elapsed.map_or(1, |since| since.as_nanos() as u64)
    };
    Some((seconds.parse().ok()?, seed.unwrap_or_else(clock)))
}

fn main() -> ExitCode {
    let arguments: Vec<String> = env::args().skip(1).collect();
    let Some((seconds, seed)) = parse(&arguments) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    println!("fuzz: seed {seed}");
    if run_all(&TARGETS, seconds, seed) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Splits the time between the targets. Each gets an even share of what is
/// left, so time lost to a pause comes off the targets after it, and the run
/// still ends `seconds` after it starts. False if any of them panicked.
fn run_all(targets: &[Target], seconds: u64, seed: u64) -> bool {
    let end = Instant::now() + Duration::from_secs(seconds);
    for (ran, target) in targets.iter().enumerate() {
        let now = Instant::now();
        let share = end.saturating_duration_since(now) / (targets.len() - ran) as u32;
        match search(target, seed, now + share) {
            Ok(count) => println!("fuzz: {} ran {count} inputs", target.name),
            Err(input) => {
                eprintln!(
                    "fuzz: {} panicked with seed {seed} on {input:?}",
                    target.name
                );
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    const CLEAN: Target = Target {
        name: "clean",
        check: |_| {},
        corpus: &["a b", "é🦀"],
        words: &["#", "\""],
    };
    const PLANTED: Target = Target {
        name: "planted",
        check: |input| assert!(!input.contains("#\"")),
        ..CLEAN
    };

    fn soon() -> Instant {
        Instant::now() + Duration::from_millis(50)
    }

    #[test]
    fn the_agentfile_corpus_parses() {
        let target = TARGETS.iter().find(|t| t.name == "agentfile").unwrap();
        let mut used = BTreeSet::new();
        for input in target.corpus.iter().filter(|input| !input.is_empty()) {
            let instructions =
                agentfile_input(input).unwrap_or_else(|errors| panic!("{input:?}: {errors:?}"));
            used.extend(instructions.into_iter().map(|instruction| instruction.name));
        }
        for definition in agentfile::INSTRUCTIONS {
            let name = definition.name;
            assert!(target.words.contains(&name), "no word is {name}");
            assert!(used.contains(name), "no corpus entry has {name}");
        }
    }

    #[test]
    fn the_agentfile_target_refuses_an_env_key_that_the_adapter_sets() {
        for key in ap::adapter::claude::SET {
            let input = format!("AGENT claude\nENV {key} 0\n");
            assert!(agentfile::parse(&input).is_ok(), "{input:?}");
            assert!(agentfile_input(&input).is_err(), "{input:?}");
        }
    }

    #[test]
    fn the_display_corpus_reaches_the_screen() {
        let display = TARGETS
            .iter()
            .find(|target| target.name == "display")
            .unwrap();
        let drawn: Vec<bool> = display
            .corpus
            .iter()
            .map(|input| display_input(input))
            .collect();
        assert_eq!(drawn, [false, false, true, false]);
    }

    #[test]
    fn only_the_input_corpus_that_offers_a_buffer_gets_an_event() {
        let input = TARGETS
            .iter()
            .find(|target| target.name == "input")
            .unwrap();
        let delivered: Vec<bool> = input
            .corpus
            .iter()
            .map(|corpus| input_input(corpus))
            .collect();
        assert_eq!(delivered, [false, false, false, true]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tiny_skia_judges_each_blit_in_the_corpus_but_the_empty_one() {
        let blit = TARGETS.iter().find(|target| target.name == "blit").unwrap();
        let judged: Vec<bool> = blit.corpus.iter().map(|input| blit_input(input)).collect();
        assert_eq!(judged, [false, true, true, true, true]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_damage_corpus_is_read_but_for_the_empty_input_and_the_change_off_the_screen() {
        let damage = TARGETS.iter().find(|t| t.name == "damage").unwrap();
        let read: Vec<bool> = damage.corpus.iter().map(|i| damage_input(i)).collect();
        assert_eq!(read, [false, true, true, false]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_screens_corpus_is_passed_on_but_for_the_empty_input() {
        let screens = TARGETS.iter().find(|t| t.name == "screens").unwrap();
        let passed: Vec<bool> = screens.corpus.iter().map(|i| screens_input(i)).collect();
        // The refused change comes in one read with the change before it,
        // which goes with it.
        assert_eq!(passed, [false, true, true, false]);
    }

    #[test]
    fn the_computer_corpus_is_carried_out_but_for_the_empty_input() {
        let computer = TARGETS.iter().find(|t| t.name == "computer").unwrap();
        let done: Vec<bool> = computer.corpus.iter().map(|i| computer_input(i)).collect();
        assert_eq!(done, [false, true, true, true, true, true, true, true]);
    }

    #[test]
    fn the_call_corpus_is_read_but_for_the_empty_input_and_the_malformed_ones() {
        let call = TARGETS.iter().find(|t| t.name == "call").unwrap();
        let read: Vec<bool> = call.corpus.iter().map(|i| call_input(i)).collect();
        assert_eq!(read, [false, true, true, true, true, true, false, false]);
    }

    #[test]
    fn the_lock_corpus_round_trips_and_refuses_malformed_models() {
        let lock = TARGETS.iter().find(|t| t.name == "lock").unwrap();
        let read: Vec<bool> = lock.corpus.iter().map(|i| lock_input(i)).collect();
        assert_eq!(read, [true, true, true, true, true, false, false]);
        let mut random = Random::new(42);
        for _ in 0..2048 {
            let input = generate(lock, &mut random);
            lock_input(&input);
        }
    }

    #[test]
    fn the_model_report_corpus_validates_and_escapes_each_case() {
        let target = TARGETS.iter().find(|t| t.name == "model-report").unwrap();
        let read: Vec<bool> = target
            .corpus
            .iter()
            .map(|i| model_report_input(i))
            .collect();
        assert_eq!(read, [false, true, true, true, false, false, false, false]);
        let mut random = Random::new(42);
        for _ in 0..2048 {
            let input = generate(target, &mut random);
            model_report_input(&input);
        }
    }

    #[test]
    fn the_compositor_corpus_holds_each_request_a_list_a_capture_a_change_a_launch_and_a_tree() {
        let target = TARGETS.iter().find(|t| t.name == "compositor").unwrap();
        let read: Vec<(bool, bool, bool, bool, bool, bool)> =
            target.corpus.iter().map(|i| compositor_input(i)).collect();
        assert_eq!(
            read,
            [
                (false, false, false, false, false, false),
                (true, false, false, false, false, false),
                (true, false, false, false, false, false),
                (false, true, false, true, false, false),
                (false, true, false, false, false, false),
                (false, false, true, false, false, false),
                (false, false, false, false, false, false),
                (true, false, false, false, false, false),
                (true, false, false, false, false, false),
                (true, false, false, false, false, false),
                (true, false, false, false, false, false),
                (false, false, false, true, false, false),
                (false, false, false, false, true, false),
                (true, false, false, false, false, false),
                (true, false, false, false, false, false),
                (false, false, false, false, false, true),
                (true, false, false, false, false, false),
            ]
        );
    }

    #[test]
    fn the_mcp_server_corpus_gets_a_result_but_for_the_empty_input_and_the_refused_one() {
        let target = TARGETS.iter().find(|t| t.name == "mcp-server").unwrap();
        let results: Vec<bool> = target.corpus.iter().map(|i| server_input(i)).collect();
        assert_eq!(results, [false, true, true, true, false, true, true]);
    }

    #[test]
    fn the_ap_mcp_corpus_gets_both_results_and_errors() {
        let target = TARGETS.iter().find(|t| t.name == "ap-mcp").unwrap();
        let got: Vec<(usize, usize)> = target.corpus.iter().map(|i| app_input(i)).collect();
        assert_eq!(
            got,
            [
                (0, 0),
                (3, 0),
                (3, 0),
                // The cancelled call gets nothing.
                (2, 0),
                (16, 1),
                (3, 0),
                (0, 2),
                (0, 5),
                (1, 1),
                (0, 2),
            ]
        );
    }

    #[test]
    fn a_cancelled_launch_leaves_no_file_open() {
        let waiting: Waiting = Mutex::new(Some(Vec::new()));
        let open = || waiting.lock().unwrap().as_ref().map(Vec::len);
        let left = OnceLock::new();
        let (sent, mut app) = std::io::pipe().unwrap();
        thread::scope(|scope| {
            scope.spawn(|| {
                ap::app::serve(
                    BufReader::new(sent),
                    std::io::sink(),
                    &|call, tool| {
                        hold_up(call, &waiting);
                        left.set(open()).unwrap();
                        carried_out(tool)
                    },
                    |error| panic!("{error}"),
                );
            });
            app.write_all(slow_call!().as_bytes()).unwrap();
            // The call is under way before the app cancels it.
            while open() == Some(0) {
                thread::yield_now();
            }
            app.write_all(
                br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":4}}"#,
            )
            .unwrap();
            drop(app);
        });
        assert_eq!(left.get(), Some(&Some(0)));
    }

    #[test]
    fn the_ap_mcp_answer_corpus_reaches_each_answer_and_each_limit() {
        let target = TARGETS.iter().find(|t| t.name == "ap-mcp-answer");
        let took: Vec<[bool; 5]> = (target.unwrap().corpus.iter())
            .map(|input| answer_input(input))
            .collect();
        let none = [false; 5];
        let only = |at: usize| std::array::from_fn(|tool| tool == at);
        assert_eq!(
            took,
            [
                none,
                // An empty list of windows is one.
                [false, true, false, false, true],
                only(4),
                only(1),
                only(0),
                only(2),
                only(3),
                none,
                only(0),
                none,
                only(2),
                none,
                only(1),
                none,
                [false, true, false, false, true],
                none,
                none,
            ]
        );
    }

    #[test]
    fn the_png_corpus_holds_every_pixel_but_for_the_empty_input_and_the_largest() {
        let target = TARGETS.iter().find(|t| t.name == "png").unwrap();
        let whole: Vec<bool> = target.corpus.iter().map(|i| png_input(i)).collect();
        assert_eq!(whole, [false, true, true, false]);
    }

    #[test]
    fn the_open_corpus_is_asked_about_only_for_https_and_a_host() {
        let open = TARGETS.iter().find(|target| target.name == "open").unwrap();
        let asked: Vec<bool> = open.corpus.iter().map(|input| open_input(input)).collect();
        assert_eq!(asked, [false, true, false, true, false, false, false]);
    }

    #[test]
    #[should_panic(expected = "ap asked")]
    fn a_url_with_a_user_asked_about_is_found() {
        same_open(
            "https://a@b.example/",
            Some("ap: open in your browser? [y/N] https://a@b.example/"),
        );
    }

    #[test]
    #[should_panic(expected = "ap asked")]
    fn a_url_with_a_backslash_asked_about_is_found() {
        same_open(r"https://evil.example\@b.example/", Some("q"));
    }

    #[test]
    #[should_panic(expected = "ap asked")]
    fn a_url_with_no_host_asked_about_is_found() {
        same_open(
            "https:///path",
            Some("ap: open in your browser? [y/N] https:///path"),
        );
    }

    #[test]
    #[should_panic(expected = "iri-string's host")]
    fn a_url_with_a_host_not_asked_about_is_found() {
        same_open("https://example.com", None);
    }

    #[test]
    #[should_panic(expected = "ap asked")]
    fn a_question_about_another_scheme_is_found() {
        same_open("http://example.com", Some("http://example.com"));
    }

    #[test]
    fn the_callback_corpus_names_the_callbacks_it_should() {
        let callback = TARGETS
            .iter()
            .find(|target| target.name == "callback")
            .unwrap();
        let named: Vec<bool> = callback
            .corpus
            .iter()
            .map(|input| callback_input(input))
            .collect();
        assert_eq!(named, [false, true, true, true, false, false, false]);
    }

    #[test]
    fn the_file_link_corpus_reads_as_iri_string_reads_it() {
        let target = TARGETS.iter().find(|target| target.name == "file-link");
        let target = target.unwrap();
        target.corpus.iter().for_each(|uri| (target.check)(uri));
        let read: Vec<Option<String>> = (target.corpus.iter())
            .map(|uri| control::file_path(uri))
            .collect();
        let path = |path: &str| Some(path.to_string());
        assert_eq!(
            read,
            [
                None,
                path("/home/me/my project/a.rs"),
                path("/home/me/café.md"),
                path("/home/me/a.rs"),
                path("/a/../b"),
                None,
                None,
                None,
                None,
                path("/home/me/a b/é.md"),
                path("/app/[id].tsx"),
                path("/a"),
            ]
        );
    }

    #[test]
    #[should_panic(expected = "iri-string")]
    fn a_file_path_read_from_a_host_with_a_space_is_found() {
        same_file_path("file://my host/a", Some("/a"));
    }

    #[test]
    #[should_panic(expected = "iri-string")]
    fn a_file_path_decoded_differently_is_found() {
        same_file_path("file:///a%2Fb", Some("/a%2Fb"));
    }

    #[test]
    #[should_panic(expected = "past a broken escape")]
    fn a_file_path_read_past_a_broken_escape_is_found() {
        same_file_path("file:///a%+1", Some("/a\u{1}"));
    }

    #[test]
    #[should_panic(expected = "iri-string")]
    fn a_file_path_read_from_another_host_is_found() {
        same_file_path("file://server/a", Some("/a"));
    }

    #[test]
    #[should_panic(expected = "iri-string")]
    fn a_file_path_misread_around_a_bracket_is_found() {
        same_file_path("file:///app/[id].tsx", Some("/app/id.tsx"));
    }

    #[test]
    #[should_panic(expected = "iri-string")]
    fn a_file_path_read_past_the_fragment_is_found() {
        same_file_path("file:///a#b#c", Some("/a#b"));
    }

    #[test]
    #[should_panic(expected = "ap read None")]
    fn a_callback_not_read_is_found() {
        same_callback("https://a.example/?redirect_uri=http://localhost:1/", None);
    }

    #[test]
    #[should_panic(expected = "names none")]
    fn a_callback_read_in_a_url_with_no_query_is_found() {
        same_callback(
            "https://a.example/#?redirect_uri=http://localhost:1/",
            Some(1),
        );
    }

    #[test]
    #[should_panic(expected = "ap read Some(1)")]
    fn a_callback_read_past_an_empty_redirect_uri_is_found() {
        same_callback(
            "https://a.example/?redirect_uri&redirect_uri=http://localhost:1/",
            Some(1),
        );
    }

    #[test]
    #[should_panic(expected = "ap read Some(1)")]
    fn a_callback_read_with_a_user_is_found() {
        same_callback(
            "https://a.example/?redirect_uri=http://a@localhost:1/",
            Some(1),
        );
    }

    #[test]
    fn a_planted_panic_is_found_and_its_input_returned() {
        let later = Instant::now() + Duration::from_secs(30);
        let input = search(&PLANTED, 7, later).unwrap_err();
        assert!(input.contains("#\""), "{input:?}");
    }

    #[test]
    fn the_same_seed_gives_the_same_inputs() {
        let run = |seed| {
            let mut random = Random::new(seed);
            (0..200)
                .map(|_| generate(&CLEAN, &mut random))
                .collect::<Vec<String>>()
        };
        assert_eq!(run(5), run(5));
        assert_ne!(run(5), run(6));
    }

    #[test]
    fn a_zero_state_doesnt_stick() {
        let mut random = Random::new(0x9E37_79B9_7F4A_7C15);
        assert_ne!(random.below(1 << 30), random.below(1 << 30));
    }

    #[test]
    fn a_clean_target_runs_until_the_deadline() {
        let started = Instant::now();
        let count = search(&CLEAN, 1, soon()).unwrap();
        assert!(count >= BATCH, "{count}");
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_passed_deadline_runs_nothing() {
        assert_eq!(search(&PLANTED, 7, Instant::now()), Ok(0));
    }

    #[test]
    fn inputs_vary() {
        let mut random = Random::new(3);
        let inputs: Vec<String> = (0..1000).map(|_| generate(&CLEAN, &mut random)).collect();
        let unique: std::collections::HashSet<&String> = inputs.iter().collect();
        assert!(unique.len() > 200, "{}", unique.len());
    }

    #[test]
    fn each_kind_of_edit_happens() {
        let target = Target {
            corpus: &["abcdefgh"],
            words: &["WORD"],
            ..CLEAN
        };
        let mut random = Random::new(3);
        let inputs: Vec<String> = (0..4000).map(|_| generate(&target, &mut random)).collect();
        let found = |test: &dyn Fn(&String) -> bool| inputs.iter().any(test);
        assert!(found(
            &|input| input.contains('W') && !input.starts_with('W')
        ));
        assert!(found(&|input| SPECIAL.iter().any(|c| input.contains(*c))));
        // Only a deletion takes out the middle and keeps both ends.
        assert!(found(&|input| input == "abgh"));
        // Only a copy repeats text with nothing new added.
        assert!(found(&|input| input == "abcabcdefgh"));
        assert!(found(&|input| input == "abc"));
    }

    #[test]
    fn the_device_corpus_reaches_the_queue() {
        let corpus = TARGETS[1].corpus;
        assert_eq!(device_input(corpus[1]), 1);
        assert_eq!(device_input(corpus[2]), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_fuse_corpus_reaches_the_files() {
        let corpus = TARGETS[2].corpus;
        assert_eq!(fuse_input(corpus[0]), 0);
        // INIT, the lookup, the open, the read, and the release.
        assert_eq!(fuse_input(corpus[1]), 5);
        assert_eq!(fuse_input(corpus[2]), 5);
        // Two lookups and their links, and nothing through a symlink.
        assert_eq!(fuse_input(corpus[3]), 4);
        // The lookup, and nothing for a node once it is forgotten.
        assert_eq!(fuse_input(corpus[4]), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[should_panic(expected = "reached outside the share")]
    fn an_answer_holding_the_outside_file_is_found() {
        // A root that holds the host file stands in for a server that
        // escaped it.
        let outside = fuse_tree().join("outside");
        let root = File::open(outside).unwrap();
        let mut server = share::Server::new(vec![share::Root::new(
            OwnedFd::from(root),
            share::Mode::ReadOnly,
        )])
        .unwrap();
        fuse_input_with(&mut server, "1 1 secret\n14 2 w:0 w:0\n15 0 1 0 w:4096\n");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_fuse_rw_corpus_changes_files_but_nothing_protected() {
        let corpus = TARGETS[3].corpus;
        assert_eq!(fuse_rw_input(corpus[0]), 0);
        // INIT, the create, the write, the truncate, and the rest.
        assert_eq!(fuse_rw_input(corpus[1]), 10);
        // The four lookups alone: every change is refused.
        assert_eq!(fuse_rw_input(corpus[2]), 4);
        // The lookup, the open, both locks, and the flush.
        assert_eq!(fuse_rw_input(corpus[3]), 5);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_root_the_guest_locked_itself_out_of_still_holds_what_is_protected() {
        // SETATTR of the root's mode to 0: SPEC.md lets the guest of an
        // `rw` share do it, and nothing protected changes.
        let mode = "4 1 w:1 w:0 0 0 0 0 0 0 w:0 w:0 w:0 w:0 w:0 w:0 w:0 w:0\n";
        assert_eq!(fuse_rw_input(mode), 1);
    }

    /// The body of a SETATTR of a node's mode to 0.
    #[cfg(target_os = "linux")]
    const LOCK: &str = "w:1 w:0 0 0 0 0 0 0 w:0 w:0 w:0 w:0 w:0 w:0 w:0 w:0";

    #[cfg(target_os = "linux")]
    #[test]
    fn a_tree_whose_modes_the_guest_took_away_is_removed() {
        let input = format!("1 1 hello.txt\n4 2 {LOCK}\n4 1 {LOCK}\n");
        let base = fuse_rw_base();
        assert_eq!(fuse_rw_input_at(&input, "root", &base), 3);
        assert!(!base.exists(), "the tree stayed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_tree_a_failing_input_locked_is_removed() {
        // A root at the tree stands in for a server that escaped it, so the
        // guest locks a file, the share's root, and the tree, and fails.
        let input = format!("1 1 root\n1 2 hello.txt\n4 3 {LOCK}\n4 2 {LOCK}\n4 1 {LOCK}\n");
        let base = fuse_rw_base();
        let run = panic::catch_unwind(|| fuse_rw_input_at(&input, ".", &base));
        let failure = run.expect_err("the input passed");
        let message = failure.downcast_ref::<String>().expect("a message");
        assert!(message.contains("outside/secret changed"), "{message}");
        assert!(!base.exists(), "the tree stayed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[should_panic(expected = "outside/secret changed")]
    fn a_change_outside_an_rw_share_is_found() {
        fuse_rw_input_at(
            "1 1 outside\n1 2 secret\n14 3 w:1 w:0\n16 0 1 0 w:3 w:0 0 w:0 w:0 bad\n",
            ".",
            &fuse_rw_base(),
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[should_panic(expected = "outside's mode changed")]
    fn a_mode_change_outside_an_rw_share_is_found() {
        fuse_rw_input_at(
            "1 1 outside\n4 2 w:1 w:0 0 0 0 0 0 0 w:0 w:0 w:0 w:511 w:0 w:0 w:0 w:0\n",
            ".",
            &fuse_rw_base(),
        );
    }

    #[test]
    fn the_git_corpus_reads_as_git_reads_it() {
        let corpus = TARGETS[4].corpus;
        // An empty loose ref and object are refused, and an empty
        // packed-refs holds no refs.
        assert_eq!(git_input(corpus[0]), 1);
        // The loose ref, and as packed-refs it holds a bad line.
        assert_eq!(git_input(corpus[1]), 1);
        assert_eq!(git_input(corpus[2]), 1);
        // Only as packed-refs.
        assert_eq!(git_input(corpus[3]), 1);
        // Only as an object.
        assert_eq!(git_input(corpus[4]), 1);
        assert_eq!(git_input(corpus[5]), 1);
    }

    #[test]
    fn the_reftable_corpus_reads_as_git_reads_it() {
        let target = TARGETS.iter().find(|t| t.name == "reftable").unwrap();
        let read: Vec<Option<usize>> = target.corpus.iter().map(|i| reftable_input(i)).collect();
        assert_eq!(read, [None, Some(0), Some(2), Some(2), Some(0), Some(2)]);
    }

    #[test]
    fn the_skill_corpus_reads_as_yaml_rust2_reads_it() {
        let corpus = TARGETS[14].corpus;
        assert_eq!(TARGETS[14].name, "skill");
        assert!(!skill_input(corpus[0]));
        for input in &corpus[1..] {
            assert!(skill_input(input), "{input:?}");
        }
    }

    #[test]
    fn the_mcp_corpus_reads_the_same_in_each_format() {
        let corpus = TARGETS[15].corpus;
        assert_eq!(TARGETS[15].name, "mcp");
        // Claude Code's examples have no `$schema`, and Codex refuses a
        // `cwd` with a `$`.
        let took = [
            (false, false),
            (true, false),
            (true, false),
            (true, true),
            (true, true),
            (false, true),
            (false, true),
            (false, true),
            (false, true),
        ];
        assert_eq!(corpus.len(), took.len());
        for (input, took) in corpus.iter().zip(took) {
            assert_eq!(mcp_input(input), took, "{input:?}");
        }
    }

    #[test]
    #[should_panic(expected = "the readers differ")]
    fn a_server_codex_reads_differently_is_found() {
        use extensions::mcp::{Server, Transport};
        let server = Server {
            name: "s".to_string(),
            by_name: Default::default(),
            transport: Transport::Stdio {
                command: "b".to_string(),
                args: Vec::new(),
                env: Default::default(),
                cwd: None,
            },
        };
        as_claude_code(r#"{"s": {"command": "a"}}"#, vec![server]);
    }

    #[test]
    #[should_panic(expected = "the readers differ")]
    fn a_type_codex_takes_wrongly_is_found() {
        use extensions::mcp::{Server, Transport};
        let server = Server {
            name: "s".to_string(),
            by_name: Default::default(),
            transport: Transport::Http {
                url: "https://a".to_string(),
                headers: Default::default(),
            },
        };
        as_claude_code(
            r#"{"s": {"type": "sse", "url": "https://a"}}"#,
            vec![server],
        );
    }

    #[test]
    #[should_panic(expected = "the readers differ")]
    fn a_server_codex_drops_is_found() {
        as_claude_code(r#"{"s": {"command": "a"}}"#, Vec::new());
    }

    #[test]
    fn the_plugin_corpus_reads_as_a_manifest() {
        let corpus = TARGETS[16].corpus;
        assert_eq!(TARGETS[16].name, "plugin");
        assert_eq!(plugin_input(corpus[0]), 0);
        for input in &corpus[1..] {
            assert!(plugin_input(input) > 0, "{input:?}");
        }
    }

    #[test]
    fn the_marketplace_corpus_reads_in_its_own_format() {
        let target = TARGETS.iter().find(|t| t.name == "marketplace").unwrap();
        // Codex refuses Claude Code's bare name under `pluginRoot`, and
        // Claude Code reads Codex's `local` source as another kind.
        let took: Vec<usize> = target.corpus.iter().map(|i| marketplace_input(i)).collect();
        assert_eq!(took, [0, 1, 2]);
    }

    #[test]
    #[should_panic(expected = "the reader parsed a manifest that is too long")]
    fn a_long_manifest_the_reader_parses_is_found() {
        too_long(Ok(Vec::new()));
    }

    #[test]
    #[should_panic(expected = "`p` leaves the marketplace")]
    fn a_path_out_of_the_marketplace_is_found() {
        use extensions::marketplace::{Entry, Source};
        inside(&[Entry {
            name: "p".to_string(),
            source: Source::Path("plugins/../../x".to_string()),
            components: None,
        }]);
    }

    #[test]
    fn the_session_corpus_is_a_session_of_each_harness() {
        let corpus = TARGETS[21].corpus;
        assert_eq!(TARGETS[21].name, "session");
        assert_eq!(session_input(corpus[0]), (false, false));
        assert_eq!(session_input(corpus[1]), (true, false));
        assert_eq!(session_input(corpus[2]), (false, true));
    }

    #[test]
    #[should_panic(expected = "the session readers differ")]
    fn a_session_serde_json_reads_differently_is_found() {
        same_session("{\"type\":\"user\"}\n", true, false);
    }

    #[test]
    fn the_json_corpus_reads_as_serde_json_reads_it() {
        let corpus = TARGETS[17].corpus;
        assert_eq!(TARGETS[17].name, "json");
        assert!(!json_input(corpus[0]));
        for input in &corpus[1..] {
            assert!(json_input(input), "{input:?}");
        }
    }

    #[test]
    fn the_control_corpus_starts_sessions_and_rewrites_the_links_inside_the_share() {
        let corpus = TARGETS[31].corpus;
        assert_eq!(TARGETS[31].name, "control");
        let read: Vec<(usize, usize)> = corpus.iter().map(|input| control_input(input)).collect();
        assert_eq!(read, [(0, 0), (1, 2), (2, 0), (0, 0)]);
    }

    /// The prompt that a run gets, whose one link is to `uri`.
    fn linked(uri: &str) -> String {
        format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{{"sessionId":"x","prompt":[{{"type":"resource_link","uri":"{uri}","name":"a"}}]}}}}"#
        )
    }

    /// The target finds a server that rewrites a link to outside the share.
    #[test]
    #[should_panic(expected = "/home/agent/work/../c in")]
    fn a_link_rewritten_to_outside_the_share_is_found() {
        Connected::default().run_gets(&linked("/home/agent/work/../c"));
    }

    #[test]
    #[should_panic(expected = "/home/agent/workshop in")]
    fn a_link_rewritten_to_beside_the_share_is_found() {
        Connected::default().run_gets(&linked("/home/agent/workshop"));
    }

    /// The target finds a server that writes a host path outside the share.
    #[test]
    #[should_panic(expected = "/srv/other in")]
    fn a_path_outside_the_share_is_found() {
        let update = acp::Message::Notification(acp::Notification::Update {
            session_id: "run1".into(),
            update: acp::SessionUpdate::ToolCall(acp::ToolCall {
                id: "c".into(),
                title: "t".into(),
                kind: acp::ToolKind::Other,
                status: acp::ToolStatus::Pending,
                content: Vec::new(),
                locations: vec![acp::Location {
                    path: "/srv/other".into(),
                    line: None,
                }],
                raw_input: None,
                raw_output: None,
            }),
        });
        let mut served = Connected::default();
        served.started.insert("run1".into());
        served.client_gets(&update.write().unwrap());
    }

    #[test]
    fn the_acp_corpus_reads_writes_and_reads_as_acp_s_types_read_it() {
        let corpus = TARGETS[30].corpus;
        assert_eq!(TARGETS[30].name, "acp");
        assert!(!acp_input(corpus[0]));
        for input in &corpus[1..] {
            assert!(acp_input(input), "{input:?}");
        }
    }

    /// ACP's types read the message by the method given, and ours by the
    /// one it names.
    #[test]
    #[should_panic(expected = "ours reads ACP's")]
    fn a_message_acp_s_types_read_differently_is_found() {
        same_as_theirs(
            acp::Method::Update,
            r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"a"}}}}"#,
        );
    }

    #[test]
    fn a_number_serde_json_writes_anew_reads_the_same() {
        same_as_theirs(
            acp::Method::Update,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call","toolCallId":"c","title":"t","rawInput":[-0,1E2,18446744073709551616]}}}"#,
        );
    }

    #[test]
    fn the_acp_frames_corpus_reads_each_frame_and_refuses_each_too_large() {
        let target = TARGETS.iter().find(|t| t.name == "acp-frames").unwrap();
        let read: Vec<_> = (target.corpus.iter())
            .map(|input| acp_frames_input(input))
            .collect();
        assert_eq!(
            read,
            [
                (0, 0, 0),
                (2, 1, 0),
                (0, 1, 0),
                (0, 0, 2),
                (0, 0, 2),
                (0, 0, 0),
            ]
        );
    }

    /// A reader that let an ACP message's frame one byte too long through,
    /// to fail on its contents.
    #[test]
    #[should_panic(expected = "Malformed for")]
    fn a_frame_too_large_refused_for_another_reason_is_found() {
        too_large(b"\x02\0\x40\0#", &ProtocolError::Malformed, "");
    }

    #[test]
    #[should_panic(expected = "65536 for")]
    fn a_frame_refused_as_too_large_at_its_limit_is_found() {
        too_large(b"\0\0\x01\0\x01", &ProtocolError::TooLarge(65536), "");
    }

    #[test]
    fn the_pass_through_corpus_reaches_the_host_or_fails_its_session() {
        let target = TARGETS.iter().find(|t| t.name == "pass-through").unwrap();
        let passed: Vec<_> = (target.corpus.iter())
            .map(|input| pass_through_input(input))
            .collect();
        assert_eq!(
            passed,
            [
                (0, false),
                (3, false),
                (1, false),
                (0, true),
                (1, false),
                (1, true),
                (1, true),
                (2, false),
                (2, false),
                (0, false),
                (0, true),
                (5, false),
            ]
        );
    }

    #[test]
    fn a_call_s_id_written_in_escapes_ends_it_unless_an_outline_has_no_room_for_it() {
        for (id, reached) in [(r"c\u0025\u005e", 1), (r"\u0061".repeat(700).as_str(), 0)] {
            let input = [
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}"#,
                r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s"}}"#,
                &format!(
                    r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s","update":{{"sessionUpdate":"tool_call_update","toolCallId":"{id}","status":"completed","rawInput":{{"a\ud83d":1,"a\ud83e":2}}}}}}}}"#
                ),
            ];
            assert_eq!(pass_through_input(&input.join("\n")), (reached, false));
        }
    }

    #[test]
    fn the_long_pass_through_corpus_reaches_the_host_only_with_what_is_short() {
        let target = (TARGETS.iter())
            .find(|t| t.name == "pass-through-long")
            .unwrap();
        let passed: Vec<_> = (target.corpus.iter())
            .map(|input| pass_through_input(input))
            .collect();
        // The update after a question. Then three calls' ends, and an error
        // for a prompt. Then the answers that fail their sessions.
        assert_eq!(
            passed,
            [
                (1, false),
                (0, false),
                (0, false),
                (0, false),
                (3, false),
                (1, false),
                (0, true),
                (0, true),
            ]
        );
    }

    #[test]
    fn the_claude_driver_corpus_reaches_the_host_and_ends_claude_code_s_input() {
        let target = TARGETS.iter().find(|t| t.name == "claude-driver").unwrap();
        let drove: Vec<_> = (target.corpus.iter())
            .map(|input| claude_input(input))
            .collect();
        assert_eq!(
            drove,
            [
                (0, true),
                (6, true),
                (3, true),
                (2, true),
                (2, true),
                (0, true),
                (4, true),
                (4, true),
                (4, true)
            ]
        );
    }

    #[test]
    fn the_codex_driver_corpus_reaches_the_host_and_ends_codex_s_input() {
        let target = TARGETS.iter().find(|t| t.name == "codex-driver").unwrap();
        let coded: Vec<_> = (target.corpus.iter())
            .map(|input| codex_input(input))
            .collect();
        assert_eq!(
            coded,
            [
                (0, false),
                (8, true),
                (3, true),
                (2, true),
                (0, false),
                (3, true),
                (1, true),
                (3, true)
            ]
        );
    }

    #[test]
    fn the_long_driver_corpora_reach_the_host_and_end_the_harness_s_input() {
        let corpus = |name: &str| TARGETS.iter().find(|t| t.name == name).unwrap().corpus;
        let claude: Vec<_> = (corpus("claude-driver-long").iter())
            .map(|input| claude_input(input))
            .collect();
        // Two calls that start and end, a plan, and the turn's end. Then a
        // turn's cost, its end, and the next turn's.
        assert_eq!(
            claude,
            [(6, true), (3, true), (0, true), (0, true), (0, true)]
        );
        let codex: Vec<_> = (corpus("codex-driver-long").iter())
            .map(|input| codex_input(input))
            .collect();
        // Two calls that start and end, and the turn's end. Then a call that
        // starts, and two turns' ends, whether or not the first turn starts.
        // Then questions with no thread, and the end of a turn that waited.
        assert_eq!(
            codex,
            [
                (5, true),
                (3, true),
                (3, true),
                (0, false),
                (1, true),
                (0, false),
                (0, false),
                (0, false)
            ]
        );
    }

    #[test]
    fn the_session_files_corpus_gives_turns_and_leaves_out_the_rest() {
        let target = TARGETS.iter().find(|t| t.name == "session-files").unwrap();
        let read: Vec<_> = (target.corpus.iter())
            .map(|input| session_files_input(input))
            .collect();
        assert_eq!(
            read,
            [
                [(0, 1), (0, 1)],
                [(10, 0), (0, 1)],
                [(7, 2), (0, 1)],
                [(0, 15), (11, 0)],
                [(0, 9), (5, 2)],
                [(0, 2), (0, 0)],
            ]
        );
    }

    #[test]
    fn the_replay_corpus_gives_turns_and_leaves_out_the_rest() {
        let target = TARGETS.iter().find(|t| t.name == "replay").unwrap();
        let replayed: Vec<_> = (target.corpus.iter())
            .map(|input| replay_input(input))
            .collect();
        assert_eq!(
            replayed,
            [
                (0, true),
                (8, false),
                (5, true),
                (3, false),
                (1, false),
                (0, true),
                (5, false),
                (3, false),
            ]
        );
    }

    #[test]
    fn the_run_transcript_corpus_is_kept_up_to_the_limit() {
        let target = TARGETS.iter().find(|t| t.name == "run-transcript").unwrap();
        let kept: Vec<_> = (target.corpus.iter())
            .map(|input| run_transcript_input(input))
            .collect();
        assert_eq!(
            kept,
            [
                [(0, false); 2],
                [(8, false); 2],
                [(6, false); 2],
                [(1, true); 2],
            ]
        );
    }

    #[test]
    #[should_panic(expected = "no turn holds")]
    fn a_message_of_no_turn_is_found() {
        turn_message(r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}"#);
    }

    #[test]
    #[should_panic(expected = "which nobody asked")]
    fn an_answer_to_no_turn_is_found() {
        let answer = br#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}"#;
        read_turns(&[answer.to_vec()], "");
    }

    const KEPT: &str = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"k3x9q2mf","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"a"}}}}"#;

    #[test]
    #[should_panic(expected = "can drive a terminal")]
    fn a_transcript_that_drives_a_terminal_is_found() {
        let line = KEPT.replace(r#""a""#, "\"\u{202e}\"");
        transcript_lines(format!("{line}\n").as_bytes());
    }

    #[test]
    #[should_panic(expected = "another session")]
    fn a_transcript_of_another_session_is_found() {
        assert_eq!(transcript_lines(format!("{KEPT}\n").as_bytes()), 1);
        let line = KEPT.replace("k3x9q2mf", "x");
        transcript_lines(format!("{line}\n").as_bytes());
    }

    #[test]
    #[should_panic(expected = "a turn during a turn")]
    fn a_second_turn_that_reaches_codex_during_a_turn_is_found() {
        let turn = b"{\"method\":\"turn/start\"}\n".to_vec();
        let mut coded = Coded {
            opened: true,
            waiting: [acp::Id::Number(1), acp::Id::Number(2)].into(),
            ..Coded::default()
        };
        let sent = vec![
            guest::session::Out::Harness(turn.clone()),
            guest::session::Out::Harness(turn),
        ];
        coded.check("", sent);
    }

    #[test]
    #[should_panic(expected = "ended during a turn")]
    fn codexs_input_that_ends_during_a_turn_is_found() {
        let mut coded = Coded {
            opened: true,
            host_ended: true,
            running: Some(acp::Id::Number(1)),
            ..Coded::default()
        };
        coded.check("", vec![guest::session::Out::End]);
    }

    #[test]
    #[should_panic(expected = "the host got")]
    fn a_request_from_claude_code_that_reaches_the_host_as_it_is_is_found() {
        let mut drove = Drove::default();
        let request = br#"{"jsonrpc":"2.0","id":1,"method":"fs/read_text_file","params":{"sessionId":"s","path":"/etc/passwd"}}"#;
        drove.check("", vec![guest::session::Out::Host(request.to_vec())]);
    }

    #[test]
    #[should_panic(expected = "Claude Code got")]
    fn a_second_prompt_that_reaches_claude_code_during_a_turn_is_found() {
        let prompt = b"{\"type\":\"user\",\"uuid\":\"u\"}\n".to_vec();
        let mut drove = Drove {
            unsent: 2,
            ..Drove::default()
        };
        let sent = vec![
            guest::session::Out::Harness(prompt.clone()),
            guest::session::Out::Harness(prompt),
        ];
        drove.check("", sent);
    }

    #[test]
    #[should_panic(expected = "a prompt got no answer")]
    fn a_prompt_that_claude_codes_result_leaves_unanswered_is_found() {
        let mut drove = Drove {
            turn: Some("u".to_owned()),
            ..Drove::default()
        };
        drove.claude_says(r#"{"type":"result"}"#);
        drove.check("", Vec::new());
    }

    #[test]
    fn a_claude_code_line_with_a_repeated_member_is_ignored() {
        let repeated_result = concat!(
            r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
            "\n",
            r#"{"type":"result","subtype":"success","is_error":false,"result":"done","is_error":true,"stop_reason":"end_turn"}"#,
            "\n",
            r#">{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"run"}}"#,
            "\n>!",
        );
        assert_eq!(claude_input(repeated_result), (0, true));

        let nested_repeated_result = concat!(
            r#">{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"hi"}]}}"#,
            "\n",
            r#"{"type":"result","meta":{"a":1,"a":2}}"#,
            "\n",
            r#">{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"run"}}"#,
            "\n>!",
        );
        assert_eq!(claude_input(nested_repeated_result), (0, true));

        let mut drove = Drove::default();
        drove
            .claude_says(r#"{"type":"control_request","request_id":"r1","request":{"a":1,"a":2}}"#);
        assert!(drove.asked.is_empty());
    }

    #[test]
    #[should_panic(expected = "the harness got")]
    fn a_prompt_that_reaches_the_harness_after_its_input_ends_is_found() {
        let prompt = br#"{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"s","prompt":[{"type":"text","text":"hi"}]}}"#;
        let mut passed = PassedThrough {
            new_sessions: 1,
            unsent: (1, 0),
            opened: true,
            host_ended: true,
            ..PassedThrough::default()
        };
        let sent = vec![
            guest::session::Out::End,
            guest::session::Out::Harness([&prompt[..], b"\n"].concat()),
        ];
        passed.check("", sent);
    }

    #[test]
    #[should_panic(expected = "the host got")]
    fn a_request_of_the_harness_that_reaches_the_host_is_found() {
        let request = br#"{"jsonrpc":"2.0","id":"t","method":"fs/read_text_file","params":{"sessionId":"s","path":"/etc/passwd"}}"#;
        let sent = vec![guest::session::Out::Host(request.to_vec())];
        PassedThrough::default().check("", sent);
    }

    #[test]
    #[should_panic(expected = "which nobody asked")]
    fn an_answer_the_harness_never_asked_for_is_found() {
        let answer = b"{\"jsonrpc\":\"2.0\",\"id\":\"q\",\"result\":{}}\n";
        let sent = vec![guest::session::Out::Harness(answer.to_vec())];
        PassedThrough::default().check("", sent);
    }

    #[test]
    #[should_panic(expected = "ACP's types refuse what ours wrote")]
    fn a_message_acp_s_types_refuse_is_found() {
        same_as_theirs(
            acp::Method::Prompt,
            r#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"s"}}"#,
        );
    }

    #[test]
    fn json_nested_too_deep_in_a_repeated_name_is_refused_by_the_reader_alone() {
        let deep = format!(
            "{{\"a\":{}{},\"a\":1}}",
            "[".repeat(JSON_DEPTH),
            "]".repeat(JSON_DEPTH)
        );
        assert!(!json_input(&deep));
    }

    #[test]
    fn brackets_in_a_json_string_dont_nest() {
        let brackets = format!("[\"\\\"{}\"]", "[".repeat(JSON_DEPTH));
        assert_eq!(depth(&brackets), 1);
        assert!(json_input(&brackets));
    }

    #[test]
    fn json_nested_past_the_readers_depth_is_refused_by_it_alone() {
        let deep = format!(
            "{}{}",
            "[".repeat(JSON_DEPTH + 1),
            "]".repeat(JSON_DEPTH + 1)
        );
        assert!(!json_input(&deep));
        assert!(serde_json::from_str::<serde_json::Value>(&deep).is_ok());
    }

    #[test]
    fn serde_json_keeps_the_last_of_a_repeated_name() {
        let input = r#"{"a":1,"b":2,"a":3}"#;
        let theirs: serde_json::Value = serde_json::from_str(input).unwrap();
        assert_eq!(theirs.to_string(), r#"{"a":3,"b":2}"#);
        assert!(json_input(input));
    }

    #[test]
    #[should_panic(expected = "the JSON readers differ")]
    fn a_value_serde_json_reads_differently_is_found() {
        let ours = extensions::json::parse(r#"{"a":[1,"x"]}"#);
        same_json(ours.as_ref(), r#"{"a":[1,"y"]}"#);
    }

    #[test]
    #[should_panic(expected = "the JSON readers differ")]
    fn a_number_serde_json_reads_differently_is_found() {
        let ours = extensions::json::parse("[1E2]");
        same_json(ours.as_ref(), "[1e3]");
    }

    #[test]
    #[should_panic(expected = "the JSON readers differ")]
    fn a_member_only_ours_has_is_found() {
        let ours = extensions::json::parse(r#"{"a":1,"b":2}"#);
        same_json(ours.as_ref(), r#"{"a":1}"#);
    }

    #[test]
    #[should_panic(expected = "serde_json refuses")]
    fn json_only_the_reader_takes_is_found() {
        let ours = extensions::json::parse("[1]");
        same_json(ours.as_ref(), "[1,]");
    }

    #[test]
    #[should_panic(expected = "serde_json takes")]
    fn json_only_serde_json_takes_is_found() {
        same_json(None, "[1]");
    }

    #[test]
    #[should_panic(expected = "the readers differ")]
    fn servers_the_readers_read_differently_are_found() {
        use extensions::mcp::{Server, Transport};
        let server = |command: &str| Server {
            name: "s".to_string(),
            by_name: Default::default(),
            transport: Transport::Stdio {
                command: command.to_string(),
                args: Vec::new(),
                env: Default::default(),
                cwd: Some("./".to_string()),
            },
        };
        same_servers(Ok(vec![server("a")]), vec![server("b")]);
    }

    #[test]
    #[should_panic(expected = "`metadata.version`")]
    fn a_skill_yaml_rust2_reads_differently_is_found() {
        let skill = extensions::skill::find("fuzz", ["SKILL.md"], &[], |_| {
            Ok(&b"---\nname: fuzz\ndescription: d\nmetadata: {version: '1'}\n---\n"[..])
        })
        .unwrap();
        same_skill(
            &skill[0],
            "name: fuzz\ndescription: d\nmetadata: {version: '2'}\n",
        );
    }

    #[test]
    #[should_panic(expected = "crates/git")]
    fn a_ref_git_reads_differently_is_found() {
        let id = git::Id::from_hex(GIT_BLOB).unwrap();
        same_ref("planted", Ok(Some(id)), None);
    }

    #[test]
    fn the_diff_corpus_diffs_as_git_diffs() {
        let corpus = TARGETS[5].corpus;
        assert_eq!(diff_input(corpus[0]), 0);
        for input in &corpus[1..] {
            assert!(diff_input(input) > 0, "{input:?}");
        }
    }

    #[test]
    #[should_panic(expected = "differ from git's")]
    fn a_hunk_git_prints_differently_is_found() {
        same_hunks("planted", b"@@ -1 +1 @@\n-a\n+b\n", b"");
    }

    #[test]
    fn the_net_corpus_is_decided() {
        let corpus = TARGETS.iter().find(|t| t.name == "net").unwrap().corpus;
        assert_eq!(net_input(corpus[0]), 0);
        assert_eq!(net_input(corpus[1]), 3);
        assert_eq!(net_input(corpus[2]), 3);
    }

    #[test]
    fn paths_normalize_as_iri_string_normalizes_them() {
        for path in [
            "",
            "/",
            "/a/./b/../c",
            "/./b/../b/%63/%7bfoo%7d",
            "/a/.%2E/%2e%2e/b",
            "//x/../y",
            "/a//b/..",
            "/%41%2f%e2%82%ac",
            "/a b",
            "/é",
            "/%",
            "/%zz",
        ] {
            same_path(path, net::normalize_path(path).as_deref());
        }
    }

    #[test]
    fn paths_decide_accepts_are_iri_string_normal_forms() {
        for target in [
            "/",
            "/a/",
            "/jgabor/agent-plus?tab=readme",
            "/%6agabor/agent%2Dplus",
            "/%41%3a%e2%82%ac",
        ] {
            let path = target.split('?').next().unwrap_or_default();
            let ours = net::request_path(target).expect(target);
            same_path(path, Some(&ours));
        }
    }

    #[test]
    #[should_panic(expected = "the proxy refuses")]
    fn a_rule_path_the_proxy_refuses_is_found() {
        rule_path_can_match("/a;b");
    }

    #[test]
    #[should_panic(expected = "iri-string")]
    fn a_path_normalized_differently_is_found() {
        same_path("/a/../b", Some("/a/b"));
    }

    #[test]
    #[should_panic(expected = "iri-string")]
    fn a_broken_escape_with_a_normal_form_is_found() {
        same_path("/a%zz", Some("/a%zz"));
    }

    #[test]
    fn the_hpack_corpus_decodes_and_encodes_back() {
        let corpus = TARGETS.iter().find(|t| t.name == "hpack").unwrap().corpus;
        for input in corpus {
            let blocks = input.chars().filter(|&c| c > '\u{ff}').count() + 1;
            assert_eq!(hpack_input(input), blocks, "{input:?}");
        }
        // The decoder refuses index 0, and nothing after it is decoded.
        assert_eq!(hpack_input("\u{82}\u{1100}\u{80}\u{1100}\u{82}"), 1);
        // A limit lowered, and a block that doesn't say so.
        assert_eq!(hpack_input("\u{82}\u{200}\u{82}"), 1);
    }

    #[test]
    fn the_h2_frames_corpus_reads_and_writes_back() {
        let corpus = TARGETS
            .iter()
            .find(|t| t.name == "h2-frames")
            .unwrap()
            .corpus;
        let counts: Vec<usize> = corpus.iter().map(|input| h2_frames_input(input)).collect();
        assert_eq!(counts, [0, 5, 6, 3, 3]);
        // A PING on a stream, and nothing after it is read.
        let ping = "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0\0\0\x08\x06\0\0\0\0\x01";
        assert_eq!(
            h2_frames_input(&format!("{ping}12345678\0\0\0\x04\x01\0\0\0\0")),
            1
        );
    }

    #[test]
    fn the_h2_frames_target_applies_acknowledged_settings() {
        // A server's SETTINGS_MAX_FRAME_SIZE of 16385, its ACK, and DATA
        // that long, which reads as two frames.
        let data = "x".repeat(16385);
        let settings = "\0\0\x06\x04\0\0\0\0\0\0\x05\0\0\x40\x01\0\0\0\x04\x01\0\0\0\0";
        let longer = format!("{settings}\0\x40\x01\0\0\0\0\0\x01{data}");
        assert_eq!(h2_frames_input(&longer), 4);
        // Before the ACK, the DATA is too long.
        let early =
            format!("\0\0\x06\x04\0\0\0\0\0\0\x05\0\0\x40\x01\0\x40\x01\0\0\0\0\0\x01{data}");
        assert_eq!(h2_frames_input(&early), 1);
        // A client's SETTINGS_HEADER_TABLE_SIZE of 0, its ACK, and HEADERS
        // whose block doesn't start by saying so.
        let table = concat!(
            "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n",
            "\0\0\x06\x04\0\0\0\0\0\0\x01\0\0\0\0",
            "\0\0\0\x04\x01\0\0\0\0",
            "\0\0\x11\x01\x05\0\0\0\x01\u{82}\u{87}\u{84}A\x0cexample.test",
        );
        assert_eq!(h2_frames_input(table), 2);
        // Each ACK applies the oldest SETTINGS it hasn't, so the second
        // ACK lowers the table, and the HEADERS after it is refused.
        let second = concat!(
            "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n",
            "\0\0\0\x04\0\0\0\0\0",
            "\0\0\x06\x04\0\0\0\0\0\0\x01\0\0\0\0",
            "\0\0\0\x04\x01\0\0\0\0",
            "\0\0\x11\x01\x05\0\0\0\x01\u{82}\u{87}\u{84}A\x0cexample.test",
            "\0\0\0\x04\x01\0\0\0\0",
            "\0\0\x11\x01\x05\0\0\0\x03\u{82}\u{87}\u{84}A\x0cexample.test",
        );
        assert_eq!(h2_frames_input(second), 5);
    }

    #[test]
    fn the_h2_streams_corpus_reaches_the_windows() {
        let corpus = TARGETS
            .iter()
            .find(|t| t.name == "h2-streams")
            .unwrap()
            .corpus;
        let counts: Vec<(usize, usize)> =
            corpus.iter().map(|input| h2_streams_input(input)).collect();
        assert_eq!(counts, [(0, 0), (4, 3), (5, 3), (4, 2), (9, 4)]);
        assert_eq!(longest_data!().len(), 9 + 16384);
        // A WINDOW_UPDATE on a stream the client never opened, and nothing
        // after it is taken.
        let idle = concat!(
            preface!(),
            "\0\0\x04\x08\0\0\0\0\x01\0\0\0\x01",
            "\0\0\0\x04\0\0\0\0\0",
        );
        assert_eq!(h2_streams_input(idle), (0, 0));
    }

    /// A server whose client has sent empty SETTINGS, and opened stream 1
    /// with a request.
    fn requested() -> Server {
        let mut server = Server::new();
        let request = concat!(
            preface!(),
            "\0\0\0\x04\0\0\0\0\0",
            "\0\0\x11\x01\x04\0\0\0\x01\u{82}\u{87}\u{84}A\x0cexample.test",
        );
        let bytes: Vec<u8> = request.chars().map(|c| c as u32 as u8).collect();
        assert!(server.read(&bytes));
        server
    }

    #[test]
    #[should_panic(expected = "the client allows 65536")]
    fn a_window_below_the_clients_is_found() {
        let mut server = requested();
        server.server.connection += 1;
        *server.server.streams.get_mut(&1).unwrap() += 1;
        server.check();
    }

    #[test]
    #[should_panic(expected = "refused 16384 bytes of DATA within its window of 16384")]
    fn data_refused_within_the_connections_window_is_found() {
        let mut server = requested();
        server.client.connection += 1;
        let data = four!(longest_data!());
        server.read(&data.chars().map(|c| c as u32 as u8).collect::<Vec<u8>>());
    }

    #[test]
    #[should_panic(expected = "refused 17 bytes of DATA on stream 1 within")]
    fn data_refused_within_its_window_is_found() {
        let mut server = requested();
        // The server's SETTINGS_INITIAL_WINDOW_SIZE of 16, and the
        // client's ACK, so the stream's window is 16.
        server.act(6 * 4 + 3);
        assert!(server.read(b"\0\0\0\x04\x01\0\0\0\0"));
        *server.client.streams.get_mut(&1).unwrap() = 17;
        server.read(b"\0\0\x11\0\0\0\0\0\x010123456789abcdefg");
    }

    #[test]
    fn the_name_check_corpus_passes() {
        let target = TARGETS.iter().find(|t| t.name == "name-check").unwrap();
        for input in target.corpus {
            assert!(name_check_input(input), "{input:?}");
        }
        assert!(!name_check_input(&HELLO.replace("host.ap", "evil.ap")));
        assert!(!name_check_input(
            "GET / HTTP/1.1\r\nHost: example.com\r\n\r\n"
        ));
    }

    #[test]
    fn requests_end_where_hyper_ends_them() {
        let host = "Host: host.ap.internal\r\n";
        for (input, served_count) in [
            format!("POST / HTTP/1.1\r\n{host}Transfer-Encoding: chunked\r\n\r\n0\r\n\r\nGET / HTTP/1.1\r\n{host}\r\n"),
            format!("POST / HTTP/1.1\r\n{host}Content-Length: 3\r\n\r\nabcGET / HTTP/1.1\r\n{host}\r\n"),
            format!("POST / HTTP/1.1\r\n{host}Content-Length: 0\r\n\r\nGET / HTTP/1.1\r\n{host}\r\n"),
            format!(
                "POST / HTTP/1.1\r\n{host}Transfer-Encoding: chunked\r\n\r\n3;a=b\r\nabc\r\n10\r\n{}\r\n0\r\nT: 1\r\n\r\nGET / HTTP/1.1\r\n{host}\r\n",
                "x".repeat(16),
            ),
            format!("\r\nGET / HTTP/1.1\r\n{host}\r\nGET /b HTTP/1.1\r\n{host}Connection: close\r\n\r\nGET / HTTP/1.1\r\n{host}\r\n"),
            format!("PUT / HTTP/1.0\r\n{host}Content-Length: 2\r\n\r\nab"),
        ]
        .into_iter()
        .zip([2, 2, 2, 2, 2, 1])
        {
            assert!(name_check_input(&input), "{input:?}");
            let served = served_requests(input.as_bytes()).0;
            assert_eq!(served.len(), served_count, "{input:?}");
        }
    }

    #[test]
    #[should_panic(expected = "hyper")]
    fn a_request_that_ends_elsewhere_is_found() {
        let passed = b"POST / HTTP/1.1\r\nHost: host.ap.internal\r\nContent-Length: 3\r\n\r\nabc";
        let mut ours = checked_requests(passed);
        assert_eq!(ours.len(), 1);
        ours[0].end -= 1;
        same_requests(passed, &ours);
    }

    #[test]
    #[should_panic(expected = "hyper")]
    fn a_request_that_names_another_host_is_found() {
        let passed = b"GET / HTTP/1.1\r\nHost: host.ap.internal\r\n\r\n";
        let mut ours = checked_requests(passed);
        assert_eq!(ours.len(), 1);
        ours[0].hosts = vec!["g".to_owned()];
        same_requests(passed, &ours);
    }

    #[test]
    #[should_panic(expected = "hyper")]
    fn a_request_hyper_has_not_finished_is_found() {
        let passed = b"POST / HTTP/1.1\r\nHost: host.ap.internal\r\nContent-Length: 3\r\n\r\nab";
        let mut ours = checked_requests(passed);
        assert_eq!(ours, []);
        let hosts = vec!["host.ap.internal".to_owned()];
        let method = "POST".to_owned();
        ours.push(Framed {
            end: passed.len(),
            method,
            hosts,
        });
        same_requests(passed, &ours);
    }

    #[test]
    #[should_panic(expected = "hyper")]
    fn a_request_for_another_host_that_both_read_is_found() {
        let passed = b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n";
        let hosts = vec!["example.com".to_owned()];
        let method = "GET".to_owned();
        same_requests(
            passed,
            &[Framed {
                end: passed.len(),
                method,
                hosts,
            }],
        );
    }

    #[test]
    #[should_panic(expected = "hyper")]
    fn a_body_hyper_refuses_is_found() {
        let passed = b"POST / HTTP/1.1\r\nHost: host.ap.internal\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n";
        same_requests(passed, &[]);
    }

    #[test]
    #[should_panic(expected = "hyper")]
    fn a_request_hyper_reads_and_the_check_misses_is_found() {
        same_requests(b"GET / HTTP/1.1\r\nHost: h\r\n\r\n", &[]);
    }

    #[test]
    fn the_request_check_corpus_passes() {
        let target = TARGETS.iter().find(|t| t.name == "request-check").unwrap();
        for input in target.corpus {
            assert!(request_check_input(input), "{input:?}");
        }
        for denied in [
            "GET /denied HTTP/1.1\r\nHost: host.ap.internal\r\n\r\n",
            "GET /allowed/../denied HTTP/1.1\r\nHost: host.ap.internal\r\n\r\n",
            "GET /allowed HTTP/1.1\r\nHost: example.com\r\n\r\n",
            "SSH-2.0-OpenSSH_9.9\r\n",
        ] {
            assert!(!request_check_input(denied), "{denied:?}");
        }
    }

    fn http2_corpus() -> Vec<Vec<u8>> {
        let target = TARGETS.iter().find(|t| t.name == "http2-check").unwrap();
        let bytes = |input: &str| input.chars().map(|c| c as u32 as u8).collect();
        target.corpus.iter().map(|input| bytes(input)).collect()
    }

    fn http2_passed(input: &[u8]) -> Vec<u8> {
        let mut check = net::NameCheck::http2("host.ap.internal");
        let mut passed = Vec::new();
        let _ = check.feed_deciding(input, &mut passed, &mut allowed);
        passed
    }

    fn paths(served: &[Served]) -> Vec<&str> {
        served.iter().map(|served| &served.path[..]).collect()
    }

    #[test]
    fn the_http2_check_corpus_passes_and_h2_serves_it() {
        let target = TARGETS.iter().find(|t| t.name == "http2-check").unwrap();
        let passes: Vec<bool> = target.corpus.iter().map(|i| http2_check_input(i)).collect();
        assert_eq!(passes, [true, true, true, true, false]);
        let corpus = http2_corpus();
        let served: Vec<_> = (corpus.iter())
            .map(|input| served_http2(&http2_passed(input)))
            .collect();
        assert_eq!(paths(&served[1].0), ["/allowed/a", "/allowed/b"]);
        assert_eq!(served[1].0[1].body, b"abc");
        assert_eq!(paths(&served[2].0), ["/allowed/c"]);
        assert_eq!(served[2].0[0].authority, None);
        assert_eq!(served[2].0[0].hosts, ["host.ap.internal"]);
        assert_eq!(served[2].0[0].body, b"abcd");
        assert!(served[2].0[0].ended);
        assert_eq!(paths(&served[3].0), ["/allowed/d", "/allowed/e"]);
        assert_eq!(served[3].0[0].body, b"x");
        assert!(!served[3].0[0].ended);
        assert_eq!(paths(&served[4].0), ["/allowed/a"]);
        // The guest's GOAWAY closes the connection.
        let stopped: Vec<bool> = served.iter().map(|(_, stopped)| *stopped).collect();
        assert_eq!(stopped, [false, false, false, true, false]);
    }

    #[test]
    fn a_path_with_a_fragment_is_refused() {
        // h2 reads this path as `/allowed`, but a lenient server may not.
        let input = concat!(
            preface!(),
            "\0\0\0\x04\0\0\0\0\0",
            "\0\0\x20\x01\x05\0\0\0\x01\u{82}\u{87}\x41\x10host.ap.internal\x04\x0a/allowed#/",
        );
        assert!(!http2_check_input(input));
        let input: Vec<u8> = input.chars().map(|c| c as u32 as u8).collect();
        assert!(paths(&served_http2(&http2_passed(&input)).0).is_empty());
    }

    #[test]
    fn a_path_h2_resets_is_refused() {
        let input = concat!(
            preface!(),
            "\0\0\0\x04\0\0\0\0\0",
            "\0\0\x20\x01\x05\0\0\0\x01\u{82}\u{87}\x41\x10host.ap.internal\x04\x0a/allowed/<",
        );
        assert!(!http2_check_input(input));
    }

    #[test]
    fn requests_are_compared_by_stream() {
        // h2 resets the guest's stream 1, which depends on itself, but not
        // what passes, since the check drops its priority.
        let input = concat!(
            preface!(),
            "\0\0\0\x04\0\0\0\0\0",
            "\0\0\x25\x01\x25\0\0\0\x01\0\0\0\x01\x10",
            "\u{82}\u{87}\x41\x10host.ap.internal\x04\x0a/allowed/a",
            "\0\0\x20\x01\x05\0\0\0\x03\u{82}\u{87}\x41\x10host.ap.internal\x04\x0a/allowed/b",
        );
        assert!(http2_check_input(input));
        let input: Vec<u8> = input.chars().map(|c| c as u32 as u8).collect();
        assert_eq!(paths(&served_http2(&input).0), ["/allowed/b"]);
        let passed = served_http2(&http2_passed(&input)).0;
        assert_eq!(paths(&passed), ["/allowed/a", "/allowed/b"]);
    }

    #[test]
    #[should_panic(expected = "h2 served")]
    fn a_request_h2_serves_and_the_check_denied_is_found() {
        let input = &http2_corpus()[4];
        same_http2(input, input, &["/allowed/a"], true);
    }

    #[test]
    #[should_panic(expected = "h2 served")]
    fn a_request_the_check_allowed_and_h2_never_serves_is_found() {
        let input = &http2_corpus()[1];
        same_http2(
            input,
            &http2_passed(input),
            &["/allowed/a", "/allowed/b", "/allowed/c"],
            false,
        );
    }

    #[test]
    #[should_panic(expected = "h2 served")]
    fn requests_h2_serves_in_another_order_are_found() {
        let input = &http2_corpus()[1];
        same_http2(
            input,
            &http2_passed(input),
            &["/allowed/b", "/allowed/a"],
            false,
        );
    }

    #[test]
    #[should_panic(expected = "h2 served")]
    fn a_body_h2_reads_otherwise_is_found() {
        let input = &http2_corpus()[1];
        let mut passed = http2_passed(input);
        let at = passed.len() - 1;
        passed[at] = b'x';
        same_http2(input, &passed, &["/allowed/a", "/allowed/b"], false);
    }

    #[test]
    #[should_panic(expected = "h2 served")]
    fn a_request_for_another_host_is_found() {
        let input = &http2_corpus()[1];
        let from = b"host.ap.internal";
        let at = input.windows(from.len()).position(|w| w == from).unwrap();
        let input = [&input[..at], b"host.ap.external", &input[at + from.len()..]].concat();
        let mut check = net::NameCheck::http2("host.ap.external");
        let mut passed = Vec::new();
        check
            .feed_deciding(&input, &mut passed, &mut |_| true)
            .unwrap();
        same_http2(&input, &passed, &["/allowed/a", "/allowed/b"], false);
    }

    #[test]
    fn the_dns_corpus_gets_answers() {
        let corpus = TARGETS[7].corpus;
        assert!(!dns_input(corpus[0]));
        for input in &corpus[1..] {
            assert!(dns_input(input), "{input:?}");
        }
    }

    #[test]
    fn the_frames_corpus_opens_flows_and_gets_answers() {
        let corpus = TARGETS.iter().find(|t| t.name == "frames").unwrap().corpus;
        let counts: Vec<(usize, usize)> = corpus.iter().map(|input| frames_input(input)).collect();
        // The ARP request gets a reply. Over IPv4, so does the SYN, which
        // gets its SYN-ACK again a second later. Over IPv6, the neighbor
        // solicitation gets an advertisement, the SYN gets nothing until
        // it is released, and the refused SYN gets a reset. The rest opens
        // nothing, and gets no answer.
        assert_eq!(
            counts,
            [
                (0, 0),
                (0, 1),
                (2, 3),
                (2, 2),
                (1, 2),
                (0, 0),
                (0, 0),
                (0, 0),
                (0, 0)
            ]
        );
    }

    /// The bytes of the second frame in `input`.
    fn second_frame(input: &str) -> Vec<u8> {
        let frame = input.chars().skip_while(|&c| c <= '\u{ff}').skip(1);
        let frame = frame.take_while(|&c| c <= '\u{ff}');
        frame.map(|c| c as u32 as u8).collect()
    }

    /// The frames corpus's IPv4 SYN, and the flow it opens.
    fn syn() -> (Vec<u8>, netstack::Flow) {
        let corpus = TARGETS.iter().find(|t| t.name == "frames").unwrap().corpus;
        let flow = netstack::Flow::Tcp {
            source: "10.0.2.15:40000".parse().unwrap(),
            destination: "93.184.216.34:443".parse().unwrap(),
        };
        (second_frame(corpus[2]), flow)
    }

    #[test]
    fn a_flow_smoltcp_reads_the_same_passes() {
        let (frame, flow) = syn();
        same_flow(&frame, &flow);
    }

    #[test]
    #[should_panic(expected = "smoltcp")]
    fn a_flow_smoltcp_reads_differently_is_found() {
        let (frame, flow) = syn();
        let netstack::Flow::Tcp {
            source,
            mut destination,
        } = flow
        else {
            unreachable!()
        };
        destination.set_port(444);
        same_flow(
            &frame,
            &netstack::Flow::Tcp {
                source,
                destination,
            },
        );
    }

    #[test]
    #[should_panic(expected = "smoltcp")]
    fn a_flow_with_a_bad_checksum_is_found() {
        let (mut frame, flow) = syn();
        // The low byte of the TCP checksum.
        frame[51] ^= 1;
        same_flow(&frame, &flow);
    }

    #[test]
    #[should_panic(expected = "smoltcp")]
    fn a_flow_behind_an_option_smoltcp_discards_is_found() {
        let corpus = TARGETS.iter().find(|t| t.name == "frames").unwrap().corpus;
        let frame: Vec<u8> = corpus[5].chars().map(|c| c as u32 as u8).collect();
        same_flow(
            &frame,
            &netstack::Flow::Tcp {
                source: "[fd61:7000::15]:40004".parse().unwrap(),
                destination: "[2606:4700::1111]:443".parse().unwrap(),
            },
        );
    }

    /// The frames corpus's IPv4 SYN, as if the stack had sent it.
    fn sent_syn() -> Vec<u8> {
        let mut frame = syn().0;
        frame[6..12].copy_from_slice(&gateway().mac);
        frame
    }

    #[test]
    fn a_sent_frame_smoltcp_reads_passes() {
        sent_reads(&sent_syn());
    }

    #[test]
    #[should_panic(expected = "smoltcp")]
    fn a_sent_frame_with_a_bad_checksum_is_found() {
        let mut frame = sent_syn();
        // The low byte of the TCP checksum.
        frame[51] ^= 1;
        sent_reads(&frame);
    }

    #[test]
    fn device_input_ignores_lines_it_cant_read() {
        assert_eq!(device_input("mem x\nset 1\nget\nwhat\nmem 0x 1\n\nrun"), 0);
    }

    static RAN: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn a_clean_run_tries_inputs_and_passes() {
        let counting = Target {
            check: |_| {
                RAN.fetch_add(1, Ordering::Relaxed);
            },
            ..CLEAN
        };
        assert!(run_all(&[counting], 1, 1));
        assert!(RAN.load(Ordering::Relaxed) >= BATCH);
    }

    /// The first target is held still for longer than the whole run, as the
    /// nightly holds the fuzzer for a bench, so no time is left for the
    /// second.
    #[test]
    fn time_lost_to_a_pause_comes_off_the_targets_after_it() {
        static FIRST: AtomicU64 = AtomicU64::new(0);
        static SECOND: AtomicU64 = AtomicU64::new(0);
        let paused = Target {
            check: |_| {
                if FIRST.fetch_add(1, Ordering::Relaxed) == 0 {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "a pause longer than the run is what this test is about"
                    )]
                    std::thread::sleep(Duration::from_secs(2));
                }
            },
            ..CLEAN
        };
        let next = Target {
            check: |_| {
                SECOND.fetch_add(1, Ordering::Relaxed);
            },
            ..CLEAN
        };
        assert!(run_all(&[paused, next], 1, 1));
        assert_eq!(SECOND.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn the_attach_corpus_draws_on_each_size_of_the_terminal() {
        let attach = TARGETS.iter().find(|t| t.name == "attach").unwrap();
        let drew: Vec<usize> = attach.corpus.iter().map(|i| attach_input(i)).collect();
        assert_eq!(drew, [0, 1, 1, 1, 3, 2, 2]);
    }

    #[test]
    fn a_terminal_drawn_again_with_a_difference_is_found() {
        let terminal = |output: &str| {
            let size = NonZeroU16::new(24).unwrap();
            let mut terminal = Terminal::new(size, size);
            // Each terminal has a screen behind the one in use.
            terminal.process(format!("\x1b[?47h\x1b[?47l{output}").as_bytes());
            terminal
        };
        let shown = || terminal("shown");
        assert_same_terminal("", &shown(), &shown());
        // The text, how a cell is drawn, the cursor, how the terminal draws
        // next, a mode, the screen behind, the scroll region, a tab stop,
        // autowrap, insert mode, a mouse encoding, and a sequence that hasn't
        // ended.
        for other in [
            "shows",
            "show\x1b[1mn\x1b[m",
            "shown\r",
            "shown\x1b[7m",
            "shown\x1b[?2004h",
            "\x1b[?47hbehind\x1b[?47l\x1b[Hshown",
            "\x1b[2;3rshown",
            "\x1b[5G\x1bH\rshown",
            "shown\x1b[?7l",
            "shown\x1b[4h",
            "shown\x1b[?1016h",
            "shown\x1b]0;title",
        ] {
            let caught = panic::catch_unwind(|| {
                assert_same_terminal("", &terminal(other), &shown());
            });
            assert!(caught.is_err(), "{other:?}");
        }
    }

    #[test]
    fn a_panic_fails_the_run() {
        assert!(!run_all(&[PLANTED], 30, 7));
    }

    #[test]
    fn targz_target_round_trips_and_handles_corrupt_input() {
        for input in ["", "a", "ab", "hello\0world\n", "\x1f\u{8b}\x08\0"] {
            targz_input(input);
        }
    }

    /// The stack that `nanocodec`'s decoder gets. On its AVX2 path, which it
    /// takes on a CPU without its whole AVX-512 set, its debug build's 16x16
    /// inverse transform takes more than the 2 MiB that a test's thread has by
    /// default. Its largest frame there, the 64x64 one's, is 7 MiB.
    const NANOCODEC_STACK: usize = 16 * 1024 * 1024;

    #[test]
    fn av1_corpus_encodes_muxes_and_decodes_bit_identically_in_nanocodec() {
        let check = || {
            let target = TARGETS.iter().find(|t| t.name == "av1").unwrap();
            let mut total_frames = 0usize;
            for &entry in target.corpus {
                total_frames += av1_input(entry);
            }
            assert!(
                total_frames >= target.corpus.len(),
                "expected every AV1 corpus entry to verify at least one frame"
            );
            // Also exercise generated mutations across arbitrary damage masks and pixels.
            let mut random = Random::new(7);
            for _ in 0..16 {
                let input = generate(target, &mut random);
                assert!(av1_input(&input) >= 1);
            }
        };
        let thread = std::thread::Builder::new()
            .name("nanocodec".to_owned())
            .stack_size(NANOCODEC_STACK)
            .spawn(check)
            .unwrap();
        if let Err(panic) = thread.join() {
            panic::resume_unwind(panic);
        }
    }

    #[test]
    #[should_panic(expected = "nanocodec")]
    fn an_av1_frame_nanocodec_decodes_differently_is_found() {
        let mut enc = av1::Encoder::new(av1::Config {
            width: 16,
            height: 16,
            base_q_idx: 0,
        })
        .unwrap();
        let y = vec![100u8; 16 * 16];
        let u = vec![128u8; 8 * 8];
        let v = vec![128u8; 8 * 8];
        let src = av1::Frame::from_i420(16, 16, &y, &u, &v).unwrap();
        let bs = enc.encode_keyframe(&src).unwrap();

        let mut wrong_y = y;
        wrong_y[0] ^= 1;
        let wrong_recon = av1::Frame::from_i420(16, 16, &wrong_y, &u, &v).unwrap();
        let mut dec = nanocodec::av1::Decoder::new();
        assert_av1_matches_nanocodec(&mut dec, &bs, &wrong_recon, 0);
    }

    #[test]
    fn tokens_corpus_and_mutations_match_o200k_base_bounds() {
        let target = TARGETS.iter().find(|t| t.name == "tokens").unwrap();
        for &entry in target.corpus {
            let (estimate, exact) = tokens_input(entry);
            assert_eq!(estimate == 0, entry.is_empty());
            assert_eq!(exact == 0, entry.is_empty());
        }
        let mut random = Random::new(7);
        for _ in 0..32 {
            let input = generate(target, &mut random);
            tokens_input(&input);
        }
    }

    #[test]
    fn a_token_count_outside_o200k_base_bounds_is_found() {
        let input = "Never push directly to main. Always run tests first.";
        let exact = bpe_openai::o200k_base().count(input);
        assert!(exact > lint::BYTES_PER_TOKEN);
        // Zero mismatch, upper-bound violation (too low), and lower-bound
        // violation (too high) must all panic against the oracle.
        for bad in [0, 1, exact * o200k_max_token_bytes() + 1] {
            let caught = panic::catch_unwind(|| assert_tokens_match_o200k_base(input, bad, exact));
            assert!(
                caught.is_err(),
                "expected o200k_base bound check to reject estimate={bad} for exact={exact}"
            );
        }
    }

    #[test]
    fn mcp_tools_corpus_and_mutations_round_trip() {
        let target = TARGETS.iter().find(|t| t.name == "mcp-tools").unwrap();
        for &entry in target.corpus {
            mcp_tools_input(entry);
        }
        let mut random = Random::new(11);
        for _ in 0..64 {
            let input = generate(target, &mut random);
            mcp_tools_input(&input);
        }
    }

    #[test]
    fn lint_targets_are_registered() {
        for name in ["lint-system", "lint-skill", "lint-overlap"] {
            assert!(
                TARGETS.iter().any(|t| t.name == name),
                "expected lint fuzz target `{name}` in TARGETS"
            );
        }
    }

    #[test]
    fn lint_system_corpus_and_mutations_keep_invariants() {
        let target = TARGETS.iter().find(|t| t.name == "lint-system").unwrap();
        let mut all = Vec::new();
        for &entry in target.corpus {
            all.extend(lint_system_input(entry));
        }
        assert!(
            all.iter().any(|f| {
                f.message.starts_with("system-size:") && f.message.contains("lines, over")
            }),
            "expected system-size (lines) in corpus findings: {all:?}"
        );
        assert!(
            all.iter()
                .any(|f| f.message.starts_with("system-size:") && f.message.contains("over 1 MiB")),
            "expected oversized system-size in corpus findings: {all:?}"
        );
        assert!(
            all.iter()
                .any(|f| f.message.starts_with("system-unread:") && f.message.contains("over 32")),
            "expected numeric system-unread in corpus findings: {all:?}"
        );
        assert!(
            all.iter().any(|f| {
                f.message.starts_with("system-unread:") && f.message.contains("over 24000")
            }),
            "expected antigravity system-unread in corpus findings: {all:?}"
        );
        assert!(
            all.iter().any(|f| f.message.starts_with("duplicate-text:")),
            "expected duplicate-text in corpus findings: {all:?}"
        );
        assert!(
            all.iter().any(|f| f.message.starts_with("rule-conflict:")),
            "expected rule-conflict in corpus findings: {all:?}"
        );

        let mut random = Random::new(13);
        for _ in 0..64 {
            let input = generate(target, &mut random);
            lint_system_input(&input);
        }
    }

    #[test]
    fn lint_skill_corpus_and_mutations_keep_invariants() {
        let target = TARGETS.iter().find(|t| t.name == "lint-skill").unwrap();
        let mut all = Vec::new();
        let mut parsed_total = 0usize;
        for &entry in target.corpus {
            let (findings, parsed) = lint_skill_input(entry);
            all.extend(findings);
            parsed_total += parsed;
        }
        assert!(
            parsed_total >= 5,
            "expected extensions::skill::find to accept corpus skills, got {parsed_total}"
        );
        assert!(
            all.iter().any(|f| {
                f.message.starts_with("skill-size:") && f.message.contains("lines, over")
            }),
            "expected skill-size (lines) in corpus findings: {all:?}"
        );
        assert!(
            all.iter()
                .any(|f| f.message.starts_with("skill-size:") && f.message.contains("over 1 MiB")),
            "expected oversized skill-size in corpus findings: {all:?}"
        );
        assert!(
            all.iter().any(|f| f.message.starts_with("duplicate-text:")),
            "expected duplicate-text in corpus findings: {all:?}"
        );
        assert!(
            all.iter().any(|f| f.message.starts_with("rule-conflict:")),
            "expected rule-conflict in corpus findings: {all:?}"
        );
        assert!(
            all.iter()
                .any(|f| f.message.starts_with("trigger-overlap:")),
            "expected trigger-overlap in corpus findings: {all:?}"
        );

        let mut random = Random::new(17);
        for _ in 0..64 {
            let input = generate(target, &mut random);
            lint_skill_input(&input);
        }
    }

    #[test]
    fn lint_overlap_corpus_and_mutations_keep_invariants() {
        let target = TARGETS.iter().find(|t| t.name == "lint-overlap").unwrap();
        let mut all = Vec::new();
        for &entry in target.corpus {
            all.extend(lint_overlap_input(entry));
        }
        assert!(
            all.iter()
                .any(|f| f.message.starts_with("trigger-overlap:")),
            "expected trigger-overlap in corpus findings: {all:?}"
        );
        assert!(
            all.iter().any(|f| {
                f.message.starts_with("trigger-overlap:")
                    && f.message.contains(r"\u{1b}")
                    && f.message.contains(r"\u{202e}")
            }),
            "expected escaped control and bidi skill names in corpus findings: {all:?}"
        );
        assert!(
            all.iter()
                .any(|f| f.message.starts_with("skill-size:") && f.message.contains("over 1 MiB")),
            "expected oversized skill-size in corpus findings: {all:?}"
        );

        let mut random = Random::new(19);
        for _ in 0..64 {
            let input = generate(target, &mut random);
            lint_overlap_input(&input);
        }
    }

    #[test]
    fn lint_invariant_checks_catch_violations() {
        let huge = vec![b'a'; lint::MAX_FILE + 100];
        assert_eq!(lint_head_bounded(&huge).len(), lint::MAX_FILE + 1);

        let bad_cases: [Vec<lint::Finding>; 5] = [
            // Out-of-order lines.
            vec![
                lint::Finding {
                    line: 5,
                    message: "rule-conflict: line 2 of ./a.md contradicts line 1".to_string(),
                },
                lint::Finding {
                    line: 3,
                    message: "rule-conflict: line 2 of ./a.md contradicts line 1".to_string(),
                },
            ],
            // Out-of-order messages on same line.
            vec![
                lint::Finding {
                    line: 3,
                    message: "system-unread: SYSTEM has 25000 bytes, over 24000".to_string(),
                },
                lint::Finding {
                    line: 3,
                    message: "system-size: SYSTEM has 201 lines, over 200".to_string(),
                },
            ],
            // Unknown rule prefix.
            vec![lint::Finding {
                line: 3,
                message: "unknown-rule: something went wrong".to_string(),
            }],
            // Raw control character in message.
            vec![lint::Finding {
                line: 3,
                message: "trigger-overlap: skills a\x1b and b share 1 of 1 word".to_string(),
            }],
            // Raw bidirectional override in message.
            vec![lint::Finding {
                line: 3,
                message: "trigger-overlap: skills a\u{202e} and b share 1 of 1 word".to_string(),
            }],
        ];
        for findings in bad_cases {
            let caught = panic::catch_unwind(|| assert_lint_findings(&findings, &[3, 5]));
            assert!(
                caught.is_err(),
                "expected assert_lint_findings to reject {findings:?}"
            );
        }
        // Line not present in input lines.
        let wrong_line = [lint::Finding {
            line: 99,
            message: "system-size: SYSTEM has 201 lines, over 200".to_string(),
        }];
        assert!(panic::catch_unwind(|| assert_lint_findings(&wrong_line, &[3])).is_err());
    }

    #[test]
    fn usage_takes_seconds_and_maybe_a_seed() {
        let of = |words: &[&str]| parse(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>());
        assert_eq!(of(&["10", "4"]), Some((10, 4)));
        assert_eq!(of(&["10"]).map(|(seconds, _)| seconds), Some(10));
        assert_eq!(of(&[]), None);
        assert_eq!(of(&["ten"]), None);
        assert_eq!(of(&["10", "x"]), None);
        assert_eq!(of(&["1", "2", "3"]), None);
    }
}

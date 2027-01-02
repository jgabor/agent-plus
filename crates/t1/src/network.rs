//! What the checks of a run's network share: how they run an agent and try
//! the network from inside its guest, and the listeners that it reaches.

use std::fmt::Debug;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::running;
use crate::scratch::{Run, Scratch};
use crate::started::{Started, started_as};

/// A Claude Code agent with the `NETWORK` lines of `network`, whose fake
/// harness reports, then sleeps.
pub fn agentfile(network: &str) -> String {
    format!("AGENT claude:0.0.0\nOS minimal\n{network}ENV FAKE_HARNESS_SLEEP 300\n")
}

/// How these checks run the agents a [`Scratch`] builds.
pub trait Runs {
    /// Runs `name` headless, and returns the run once its harness reported,
    /// with the run's name.
    fn run(&self, name: &str) -> (Started, String);

    /// Runs `name` as [`Runs::run`] does, with `flags` too.
    fn run_with(&self, name: &str, flags: &[&str]) -> (Started, String);

    /// Runs `script` in the guest of the run `name`, and returns its lines.
    fn try_network(&self, name: &str, script: &str) -> Vec<String>;

    /// Stops `run`, the run `name`, and returns once its network process has
    /// ended, so that nothing of the run connects anywhere from then on.
    fn stop(&self, name: &str, run: Started);
}

impl Runs for Scratch {
    fn run(&self, name: &str) -> (Started, String) {
        self.run_with(name, &[])
    }

    fn run_with(&self, name: &str, flags: &[&str]) -> (Started, String) {
        let mut command = self.command(&["run", name, "-p", "Try the network."]);
        let run = Run::start(self, command.args(flags));
        (run.process, run.name)
    }

    fn try_network(&self, name: &str, script: &str) -> Vec<String> {
        let script = format!("{TRY}{script}");
        let tried = self.ap(&["exec", name, "bash", "-c", &script]);
        let stdout = String::from_utf8_lossy(&tried.stdout).into_owned();
        println!("{stdout}{}", String::from_utf8_lossy(&tried.stderr));
        assert_eq!(tried.status.code(), Some(0), "{tried:?}");
        stdout.lines().map(str::to_owned).collect()
    }

    fn stop(&self, name: &str, mut run: Started) {
        let network = network_processes(run.0.id());
        assert!(!network.is_empty(), "the run has no network process");
        let stopped = self.ap(&["stop", name]);
        assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
        let _ = run.0.wait();
        let deadline = Instant::now() + SEEN_WITHIN;
        while network.iter().any(|pid| running(*pid)) {
            assert!(Instant::now() < deadline, "the network process goes on");
            #[expect(
                clippy::disallowed_methods,
                reason = "polls for the condition it waits for"
            )]
            thread::sleep(LOOK_EVERY);
        }
    }
}

/// The guest's attempts. Each prints one line: its label, and the line the
/// destination sent back, `failed`, or that no answer came. So a hang never
/// passes for a refusal. The error of one that failed is on standard error.
/// A UDP answer is read with one call, because `read` takes a byte at a time,
/// and the rest of the datagram with it.
///
/// `LIMIT` is how many seconds anything in the guest may take: a guard
/// against a hang, and past the 60 seconds after which the proxy drops a UDP
/// answer.
const TRY: &str = r#"
LIMIT=120
try() {
  out=$(timeout $LIMIT bash -c 'exec 3<>"/dev/$0/$1/$2" && printf "ping\n" >&3 && '"$5" "$1" "$3" "$4")
  case $? in
    0) echo "$2 $out" ;;
    124) echo "$2 got no answer in $LIMIT seconds" ;;
    *) echo "$2 failed" ;;
  esac
}
tcp() {
  try tcp "$@" 'read -r reply <&3 && echo "$reply"'
}
udp() {
  try udp "$@" 'reply=$(dd bs=512 count=1 status=none <&3) && [ -n "$reply" ] && echo "$reply"'
}
"#;

/// Lines of the guest's script that run each of `lines` at the same time,
/// each under the limits it has alone, and print what each printed, in the
/// order of `lines`.
pub fn side_by_side(lines: &[String]) -> String {
    let mut script = String::from("{\n");
    for (at, line) in lines.iter().enumerate() {
        script +=
            &format!("{{\n{line}\n}} | while IFS= read -r said; do echo \"{at} $said\"; done &\n");
    }
    script + "wait\n} | sort -s -n -k1,1 | cut -d' ' -f2-\n"
}

/// How long a check waits for what a listener should see, as a guard against
/// a hang.
const SEEN_WITHIN: Duration = Duration::from_secs(60);
/// How long a listener's thread waits before it looks for more again.
const LOOK_EVERY: Duration = Duration::from_millis(10);

/// What a listener saw, as the threads that serve it note it.
pub struct Seen<T = String>(Arc<Mutex<Noted<T>>>);

struct Noted<T> {
    all: Vec<T>,
    /// How many connections or datagrams are being served.
    serving: usize,
    /// How many times the listener found nothing more to take.
    found_none: usize,
}

impl<T: Clone + Debug + Send + 'static> Seen<T> {
    /// Serves each connection or datagram that `take` gives on a thread of
    /// its own with `serve`, which notes what it saw. `take` fails with
    /// `WouldBlock` while there is none.
    fn start<I: Send + 'static>(
        take: impl Fn() -> io::Result<I> + Send + 'static,
        serve: impl Fn(I, &dyn Fn(T)) + Send + Sync + 'static,
    ) -> Seen<T> {
        let noted = Arc::new(Mutex::new(Noted {
            all: Vec::new(),
            serving: 0,
            found_none: 0,
        }));
        let seen = Seen(Arc::clone(&noted));
        let serve = Arc::new(serve);
        thread::spawn(move || {
            loop {
                match take() {
                    Ok(taken) => {
                        noted.lock().unwrap().serving += 1;
                        let (noted, serve) = (Arc::clone(&noted), Arc::clone(&serve));
                        thread::spawn(move || {
                            serve(taken, &|saw| noted.lock().unwrap().all.push(saw));
                            noted.lock().unwrap().serving -= 1;
                        });
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        noted.lock().unwrap().found_none += 1;
                    }
                    Err(_) => {}
                }
            }
        });
        seen
    }

    /// Serves each connection to `listener` as [`Seen::start`] does.
    pub fn listen(
        listener: TcpListener,
        serve: impl Fn(TcpStream, &dyn Fn(T)) + Send + Sync + 'static,
    ) -> Seen<T> {
        listener.set_nonblocking(true).unwrap();
        let take = move || {
            let taken = listener.accept();
            if matches!(&taken, Err(error) if error.kind() == ErrorKind::WouldBlock) {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "polls for the condition it waits for"
                )]
                thread::sleep(LOOK_EVERY);
            }
            let (stream, _) = taken?;
            // On macOS, it starts as its listener is, and each read would
            // fail until the guest sends.
            stream.set_nonblocking(false)?;
            Ok(stream)
        };
        Seen::start(take, serve)
    }

    /// What it saw, once that is at least `want` things.
    #[track_caller]
    pub fn settled(&self, want: usize) -> Vec<T> {
        self.once(|noted| noted.all.len() >= want)
    }

    /// All it saw, for a check that nothing else came. What could connect to
    /// it must have ended, as [`Runs::stop`] makes sure, so whatever it sent
    /// waits here already, unless a relay passes it on, as one does on a Mac
    /// for [`crate::outward::listen_outward`]. Wait for that with
    /// [`Seen::settled`] first.
    #[track_caller]
    pub fn all(&self) -> Vec<T> {
        // The next time it finds none may be from a look before this.
        let looks = self.0.lock().unwrap().found_none + 2;
        self.once(|noted| noted.found_none >= looks && noted.serving == 0)
    }

    #[track_caller]
    fn once(&self, done: impl Fn(&Noted<T>) -> bool) -> Vec<T> {
        let deadline = Instant::now() + SEEN_WITHIN;
        loop {
            let noted = self.0.lock().unwrap();
            if done(&noted) {
                return noted.all.clone();
            }
            assert!(
                Instant::now() < deadline,
                "it saw only {:?}, and still serves {}",
                noted.all,
                noted.serving
            );
            drop(noted);
            #[expect(
                clippy::disallowed_methods,
                reason = "polls for the condition it waits for"
            )]
            thread::sleep(LOOK_EVERY);
        }
    }
}

/// Answers each TCP connection's first line with `<tag>:<line>`. Notes the
/// line, and `closed` when the guest closes the connection.
pub fn tcp_echo(listener: TcpListener, tag: &'static str) -> Seen {
    Seen::listen(listener, move |mut stream, note| {
        let mut line = String::new();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let _ = reader.read_line(&mut line);
        note(format!("tcp {}", line.trim_end()));
        let _ = stream.write_all(format!("{tag}:{line}").as_bytes());
        let mut rest = Vec::new();
        let _ = reader.read_to_end(&mut rest);
        note("closed".to_owned());
    })
}

/// Answers each datagram with `<tag>:<datagram>`, and notes it. It prints it
/// too, so a check that fails for want of an answer says whether the datagram
/// came.
pub fn udp_echo(socket: UdpSocket, tag: &'static str) -> Seen {
    socket.set_read_timeout(Some(LOOK_EVERY)).unwrap();
    let answering = socket.try_clone().unwrap();
    let take = move || {
        let mut buffer = [0; 512];
        let (len, from) = socket.recv_from(&mut buffer)?;
        Ok((String::from_utf8_lossy(&buffer[..len]).into_owned(), from))
    };
    Seen::start(take, move |(text, from), note| {
        println!("the {tag} listener got {text:?} over UDP");
        note(format!("udp {}", text.trim_end()));
        let _ = answering.send_to(format!("{tag}:{text}").as_bytes(), from);
    })
}

/// The processes under `root` that started as the network process.
pub fn network_processes(root: u32) -> Vec<u32> {
    started_as(root, b"ap-network\0")
}

use super::repo::{check_clone, with_repo};
use super::*;

// spec(Sources): `ap build` fetches each source without credentials first.
#[test]
fn a_source_that_needs_credentials_fails_without_them_and_names_the_source() {
    let scratch = Scratch::new("repo-private");
    let remote = Remote::serve(&scratch, "secret", Access::Private);
    let marker = helper_ran(&scratch);
    let helper = format!(
        "[credential]\n\thelper = \"!f() {{ touch {}; echo username=u; echo password=p; }}; f\"\n",
        marker.display()
    );
    fs::write(scratch.home.join(".gitconfig"), &helper).unwrap();
    append(&scratch.system_config(), &helper);
    fs::write(
        scratch.home.join(".netrc"),
        "machine localhost login u password p\n",
    )
    .unwrap();
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));
    // Nor does the configuration of a repository the build runs in.
    common::repo::run(&dir, &["init", "-q"]);
    let helper = format!("!f() {{ touch {}; }}; f", marker.display());
    common::repo::run(&dir, &["config", "credential.helper", &helper]);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    // It asks for your git credentials, which the build didn't approve.
    let asked = format!("\n  CREDENTIALS {}\n", remote.url);
    assert!(message.contains(&asked), "{message}");
    assert!(!marker.exists(), "a credential helper ran");
    assert!(remote.server.requests() > 0);
    assert!(source_lines(&dir).is_empty());
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

/// A server that asks for a login gets none from the file that `NETRC` names,
/// and one that asks for a Kerberos ticket gets no second request. By
/// default, `git` makes one even when you have no ticket.
// spec(Sources): `ap build` fetches each source without credentials first.
#[test]
fn a_fetch_without_credentials_uses_neither_your_netrc_variable_nor_kerberos() {
    let sent = [
        ("repo-netrc-variable", Access::Private),
        ("repo-kerberos", Access::Kerberos),
    ]
    .map(|(name, access)| {
        let scratch = Scratch::new(name);
        let remote = Remote::serve(&scratch, "secret", access);
        let netrc = scratch.root.join("netrc");
        fs::write(&netrc, "machine localhost login u password p\n").unwrap();
        let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));
        let output = scratch.ap_with(&dir, &["build"], &[("NETRC", &netrc)]);
        assert_eq!(output.status.code(), Some(1));
        let message = stderr(&output);
        let asked = format!("\n  CREDENTIALS {}\n", remote.url);
        assert!(message.contains(&asked), "{message}");
        remote.server.authorizations()
    });
    assert_eq!(sent, [[None], [None]]);
}

/// The user and password that only the credential helper knows.
const USER: &str = "helper-user-3b1e";
const PASSWORD: &str = "helper-password-9c4d";

/// The `Authorization` header that signs in as [`USER`] with [`PASSWORD`].
pub(super) const SIGNED_IN: &str = "Basic aGVscGVyLXVzZXItM2IxZTpoZWxwZXItcGFzc3dvcmQtOWM0ZA==";

/// A value that only the global git configuration holds.
const CONFIGURED: &str = "configured-value-71a8";

/// Writes a global git configuration into the test's home, with a credential
/// helper that gives [`USER`] and [`PASSWORD`], and [`CONFIGURED`]. It
/// returns the file the helper leaves when it gives them.
pub(super) fn credential_helper(scratch: &Scratch) -> PathBuf {
    let marker = helper_ran(scratch);
    let helper = format!(
        "!f() {{ test \\\"$1\\\" = get || exit 0; touch {}; echo username={USER}; echo password={PASSWORD}; }}; f",
        marker.display()
    );
    fs::write(
        scratch.home.join(".gitconfig"),
        format!("[credential]\n\thelper = \"{helper}\"\n[apTest]\n\tvalue = {CONFIGURED}\n"),
    )
    .unwrap();
    marker
}

/// The file a test's credential helper, such as [`credential_helper`],
/// leaves when it runs.
fn helper_ran(scratch: &Scratch) -> PathBuf {
    scratch.root.join("helper-ran")
}

/// A git configuration that signs in to every host, with a header.
fn signed_in_header() -> String {
    format!("[http]\n\textraHeader = Authorization: {SIGNED_IN}\n")
}

/// Rebuilds the agent in `dir` as [`all_hits`] does, and fails the test
/// unless every layer is a hit, `server` saw no request, and no
/// credential helper ran.
pub(super) fn rebuild_hits(scratch: &Scratch, dir: &Path, server: &common::git_server::GitServer) {
    let requests = server.requests();
    all_hits(scratch, dir);
    assert_eq!(server.requests(), requests, "a rebuild made a request");
    assert!(
        !helper_ran(scratch).exists(),
        "a rebuild ran the credential helper"
    );
}

// spec(Sources): A private source then uses your own git credentials: your ssh-agent and the credential helpers in your system and global git configuration.
// spec(Sources): They are used on your host, only during the build, and they never reach the guest.
// spec(Sources): A source that needs them is a [grant](#grants), because an Agentfile could otherwise copy your private code into its agent.
// spec(Grants): | Your git credentials, for sources that need them | `REPO`, `PLUGIN`, `SKILL`, `MCP` |
// spec(Grants): A grant widens when the Agentfile asks for anything in the table, other than network policy, that the approval doesn't hold, such as a new path, write access to an approved one, or a secret that becomes `visible`.
// spec(Sources): When the lockfile doesn't record that a source needs them, `ap build` finds out only when its fetch without them fails, and asks you for that grant then, before it uses them.
#[test]
fn a_private_source_uses_your_credential_helper_once_you_approve_it() {
    let scratch = Scratch::new("repo-credentials");
    let remote = Remote::serve(&scratch, "secret", Access::Password(SIGNED_IN));
    let marker = credential_helper(&scratch);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}\n")));
    let grant = format!("CREDENTIALS {url}\n");
    let signed_in = Some(SIGNED_IN.to_string());

    // A build that you don't approve them for fetches nothing with them.
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.contains(&format!("\n  {grant}")), "{message}");
    assert!(!marker.exists(), "a credential helper ran");
    assert!(remote.server.requests() > 0);
    assert!(
        remote.server.authorizations().iter().all(Option::is_none),
        "a request had credentials"
    );
    assert!(source_lines(&dir).is_empty());
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    // Once you do, the build fetches without them first, then with them.
    let first = remote.server.requests();
    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(marker.exists(), "the credential helper didn't run");
    let sent = remote.server.authorizations();
    // The fetch without them is refused. Then git, with them, asks without
    // them, as it always does first, is refused, and signs in.
    assert_eq!(
        sent[first..first + 3],
        [None, None, signed_in.clone()],
        "{sent:?}"
    );
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {url} HEAD refs/heads/main {} credentials",
            remote.head()
        )]
    );
    let label = format!("REPO {url}");
    let image = layer_image(&scratch, "notes", &label);
    check_clone(
        &unpacked(&scratch, &image, "/home/agent/git/secret"),
        &remote.work,
        remote.head(),
    );
    // Nothing that the helper gave or your configuration holds reaches the
    // guest, nor the lockfile.
    let lockfile = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    for layer in &scratch.agent("notes").layers {
        if layer.instruction == "OS minimal" {
            continue;
        }
        let image = Layers::new(scratch.store()).get(&layer.digest).unwrap();
        for text in [USER, PASSWORD, CONFIGURED] {
            assert!(!holds(&image, text), "{} holds {text}", layer.instruction);
            assert!(!lockfile.contains(text), "the lockfile holds {text}");
        }
    }
    // `ap inspect` lists the grant.
    let inspect = scratch.ap(&dir, &["inspect", "notes"]);
    assert!(
        stdout(&inspect).contains(&format!("\n  {grant}")),
        "{}",
        stdout(&inspect)
    );
    let listed = scratch.ap(&dir, &["inspect", "--grants", "notes"]);
    assert!(stdout(&listed).contains(&grant), "{}", stdout(&listed));

    // A rebuild with nothing changed fetches nothing, and keeps the grant.
    fs::remove_file(&marker).unwrap();
    rebuild_hits(&scratch, &dir, &remote.server);
    let again = scratch.ap(&dir, &["inspect", "--grants", "notes"]);
    assert_eq!(stdout(&again), stdout(&listed));

    // A locked commit that neither the store nor the download cache holds
    // is fetched without credentials first, then with yours. A lock that
    // doesn't mark the source, such as one written while it was public,
    // gains the mark.
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    fs::write(
        dir.join("Agentfile.lock"),
        lock.replace(" credentials\n", "\n"),
    )
    .unwrap();
    let rm = scratch.ap(&dir, &["rm", "notes"]);
    assert_eq!(rm.status.code(), Some(0), "{}", stderr(&rm));
    common::seed_os(&scratch.store());
    fs::remove_dir_all(scratch.home.join(".cache/ap/git")).unwrap();
    let first = remote.server.requests();
    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(marker.exists(), "the credential helper didn't run");
    let sent = remote.server.authorizations();
    // The fetch without them is refused. Then git, with them, asks without
    // them, as it always does first, is refused, and signs in.
    assert_eq!(
        sent[first..first + 3],
        [None, None, signed_in.clone()],
        "{sent:?}"
    );
    assert_eq!(
        fs::read_to_string(dir.join("Agentfile.lock")).unwrap(),
        lock
    );
    fs::remove_file(&marker).unwrap();

    // A rebuild that adds another private source asks again, and fetches
    // nothing with credentials until you approve them for it.
    let other = Remote::serve(&scratch, "hidden", Access::Password(SIGNED_IN));
    let both = with_repo(&format!("REPO {url}\nREPO {}\n", other.url));
    scratch.write_agentfile(&dir, &both);
    let output = build_unattended(&scratch, &dir);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let wider = format!(
        "asks for more than you approved:\n  CREDENTIALS {}\n",
        other.url
    );
    assert!(message.contains(&wider), "{message}");
    assert!(!marker.exists(), "a credential helper ran");
    assert!(other.server.authorizations().iter().all(Option::is_none));
    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(1));
    assert!(!marker.exists(), "a credential helper ran");
    let more = format!("CREDENTIALS {}\n", other.url);
    let output = scratch.ap_granting(&dir, &["build"], &[], &format!("{grant}{more}"));
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(other.server.authorizations().contains(&signed_in));
}

/// What your credentials fetched is kept apart, so neither another source
/// that names its commit nor the same source without the grant takes it from
/// the download cache or the store.
// spec(Sources): A source that needs them is a [grant](#grants), because an Agentfile could otherwise copy your private code into its agent.
// spec(Sources): The lockfile records it, so a later build asks before it fetches.
#[test]
fn what_your_credentials_fetched_reaches_no_source_without_the_grant() {
    let scratch = Scratch::new("repo-credentials-apart");
    let remote = Remote::serve(&scratch, "secret", Access::Password(SIGNED_IN));
    let marker = credential_helper(&scratch);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}\n")));
    let grant = format!("CREDENTIALS {url}\n");
    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    fs::remove_file(&marker).unwrap();

    let commit = remote.head();
    let elsewhere = format!("https://localhost:1/copy.git@{commit}");
    let other = scratch.project("other", &with_repo(&format!("REPO {elsewhere}\n")));
    let output = scratch.ap(&other, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("localhost:1"),
        "{}",
        stderr(&output)
    );

    // A lock that marks the source asks for the grant before it fetches,
    // even though the store holds the layer.
    let copy = scratch.project("copy", &with_repo(&format!("REPO {url}\n")));
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    assert!(lock.contains(" credentials\n"), "{lock}");
    fs::write(copy.join("Agentfile.lock"), &lock).unwrap();
    let requests = remote.server.requests();
    let output = scratch.ap(&copy, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains(&format!("\n  {grant}")),
        "{}",
        stderr(&output)
    );
    assert_eq!(
        remote.server.requests(),
        requests,
        "it fetched before it asked"
    );

    // A lock that doesn't mark it can't take the layer from the store.
    let unmarked = lock.replace(" credentials\n", "\n");
    fs::write(copy.join("Agentfile.lock"), unmarked).unwrap();
    let output = scratch.ap(&copy, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains(&format!("\n  {grant}")),
        "{}",
        stderr(&output)
    );
    assert!(remote.server.requests() > requests);
    assert!(!marker.exists(), "a credential helper ran");
    let built: Vec<String> = (scratch.agents().list().unwrap().agents.into_iter())
        .map(|agent| agent.name)
        .collect();
    assert_eq!(built, ["notes"]);
}

/// Your `~/.netrc`, and a header that your system or global configuration
/// sends.
// spec(Sources): With your credentials, `git` also reads the rest of your system and global configuration and your `~/.netrc`, as it always does.
#[test]
fn a_private_source_signs_in_from_your_netrc_or_configuration_once_you_approve_it() {
    let netrc = format!("machine localhost login {USER} password {PASSWORD}\n");
    let header = signed_in_header();
    signs_in_with("repo-netrc", |scratch| scratch.home.join(".netrc"), &netrc);
    signs_in_with(
        "repo-header",
        |scratch| scratch.home.join(".gitconfig"),
        &header,
    );
    signs_in_with("repo-system-header", Scratch::system_config, &header);
}

/// A credential helper that only your system configuration names, as
/// Xcode's and Homebrew's git name `osxkeychain`.
// spec(Sources): A private source then uses your own git credentials: your ssh-agent and the credential helpers in your system and global git configuration.
#[test]
fn a_private_source_uses_the_credential_helper_in_your_system_configuration() {
    let helper = format!(
        "[credential]\n\thelper = \"!f() {{ echo username={USER}; echo password={PASSWORD}; }}; f\"\n"
    );
    signs_in_with("repo-system-helper", Scratch::system_config, &helper);
}

/// The helper gives nothing unless both hold.
// spec(Sources): With them, a credential helper finds git's own programs on its `PATH`, and not where `git --exec-path` says.
#[test]
fn a_credential_helper_finds_the_programs_of_git_on_its_path() {
    let helper = format!(
        "[credential]\n\thelper = \"!f() {{ command -v git-remote-https > /dev/null || exit 1; \
         test ! -e $(git --exec-path)/git-remote-https || exit 1; \
         echo username={USER}; echo password={PASSWORD}; }}; f\"\n"
    );
    signs_in_with(
        "repo-helper-path",
        |scratch| scratch.home.join(".gitconfig"),
        &helper,
    );
}

/// Checks that a build signs in with what `text`, at the end of the file
/// that `file` names, gives, once you approve your git credentials, and not
/// before.
fn signs_in_with(name: &str, file: impl Fn(&Scratch) -> PathBuf, text: &str) {
    let scratch = Scratch::new(name);
    let remote = Remote::serve(&scratch, "secret", Access::Password(SIGNED_IN));
    append(&file(&scratch), text);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}\n")));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(remote.server.authorizations().iter().all(Option::is_none));
    let grant = format!("CREDENTIALS {url}\n");
    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        (remote.server.authorizations()).contains(&Some(SIGNED_IN.to_string())),
        "{:?}",
        remote.server.authorizations()
    );
}

/// A remote that refuses a fetch for a reason other than credentials fails
/// the build, and isn't asked again with them, even when you approved them.
#[test]
fn a_remote_that_refuses_for_another_reason_is_not_asked_with_credentials() {
    let scratch = Scratch::new("repo-forbidden");
    let remote = Remote::serve(&scratch, "secret", Access::Forbidden);
    let marker = credential_helper(&scratch);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}\n")));
    let output = scratch.ap_granting(&dir, &["build"], &[], &format!("CREDENTIALS {url}\n"));
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(
        message.contains(url.as_str()) && message.contains("403"),
        "{message}"
    );
    assert!(!marker.exists(), "a credential helper ran");
    assert_eq!(remote.server.authorizations(), [None]);
    assert!(source_lines(&dir).is_empty());
}

/// A source whose server redirects to a private repository on another host
/// gets none of your credentials for that host, even once you approve them
/// for the source, and even when your configuration follows every redirect,
/// or the source's own. A source pinned to a commit skips `git ls-remote`,
/// and `git fetch` follows no redirect either.
// spec(Sources): With them, `git` follows no redirect, so they reach only the host of the source you approved them for.
// spec(Sources): With them, a source whose server redirects fails with an error that says so.
#[test]
fn a_source_that_redirects_gets_none_of_your_credentials() {
    let scratch = Scratch::new("repo-redirect");
    let private = Remote::serve(&scratch, "secret", Access::Password(SIGNED_IN));
    let empty = scratch.root.join("redirects");
    fs::create_dir_all(&empty).unwrap();
    let redirect = git_server(&empty, Access::Redirect(private.server.port));
    let marker = credential_helper(&scratch);
    let url = redirect.url("secret.git");
    let follow = "\tfollowRedirects = true\n";
    append(
        &scratch.home.join(".gitconfig"),
        &format!("[http]\n{follow}[http \"{url}\"]\n{follow}"),
    );
    let pinned = format!("{url}@{}", private.head());
    for (source, what) in [(url.as_str(), "ls-remote"), (&pinned, "fetch")] {
        let dir = scratch.project("notes", &with_repo(&format!("REPO {source}\n")));
        let requests = redirect.requests();
        let output = scratch.ap_granting(&dir, &["build"], &[], &format!("CREDENTIALS {url}\n"));
        assert!(redirect.requests() > requests);
        assert!(
            private.server.authorizations().iter().all(Option::is_none),
            "{:?}",
            private.server.authorizations()
        );
        assert!(!marker.exists(), "a credential helper ran");
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        let message = stderr(&output);
        assert!(message.starts_with("Agentfile:3: "), "{message}");
        let redirected = format!("git {what} failed, because the source redirected");
        assert!(
            message.contains(url.as_str()) && message.contains(&redirected),
            "{message}"
        );
        assert!(source_lines(&dir).is_empty());
        assert!(scratch.agents().list().unwrap().agents.is_empty());
    }
}

/// A source whose server names a URI on another host for a file gets none
/// of your credentials for that host, even when your configuration lets
/// `git` download packs from such a URI. The source's own server then sends
/// everything.
// spec(Sources): With them, `git` downloads nothing from another host that the source names, whatever your configuration says, so a source that leaves out objects for that host to send fails.
#[test]
fn a_source_that_names_a_packfile_uri_gets_none_of_your_credentials() {
    let scratch = Scratch::new("repo-packfile-uri");
    let (source, other) = private_source_and_other_host(&scratch, Access::Password(SIGNED_IN));
    name_packfile_uri(&source, &other);
    append(
        &scratch.home.join(".gitconfig"),
        "[fetch]\n\turiProtocols = https\n",
    );
    let asked = fetch_with_plain_git(&scratch, &source, &other);

    let url = &source.url;
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}\n")));
    let output = scratch.ap_granting(&dir, &["build"], &[], &format!("CREDENTIALS {url}\n"));
    assert_eq!(other.authorizations(), asked);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let image = layer_image(&scratch, "notes", &format!("REPO {url}"));
    check_clone(
        &unpacked(&scratch, &image, "/home/agent/git/secret"),
        &source.work,
        source.head(),
    );
}

/// A server can name such a URI to a `git` that didn't ask for one, whatever
/// your configuration says, and `git` downloads it all the same.
// spec(Sources): With them, `git` downloads nothing from another host that the source names, whatever your configuration says, so a source that leaves out objects for that host to send fails.
#[test]
fn a_source_that_insists_on_a_packfile_uri_gets_none_of_your_credentials() {
    let scratch = Scratch::new("repo-packfile-uri-unasked");
    let (source, other) = private_source_and_other_host(&scratch, Access::PackfileUris(SIGNED_IN));
    name_packfile_uri(&source, &other);
    let asked = fetch_with_plain_git(&scratch, &source, &other);

    let url = &source.url;
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}\n")));
    let output = scratch.ap_granting(&dir, &["build"], &[], &format!("CREDENTIALS {url}\n"));
    assert_eq!(other.authorizations(), asked);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let message = stderr(&output);
    assert!(
        message.contains(url.as_str()) && message.contains("named a URI to download them from"),
        "{message}"
    );
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

/// A `:` in the path of your download cache would split the directory that
/// keeps `git` from such a URI in two, so `git` fetches nothing there.
// spec(Sources): With them, a fetch fails with an error when the path of your cache directory contains a `:`.
#[test]
fn a_cache_path_with_a_colon_gives_no_host_your_credentials() {
    let scratch = Scratch::new("repo-cache-colon");
    let (source, other) = private_source_and_other_host(&scratch, Access::PackfileUris(SIGNED_IN));
    name_packfile_uri(&source, &other);
    let url = &source.url;
    let pinned = format!("{url}@{}", source.head());
    let dir = scratch.project("notes", &with_repo(&format!("REPO {pinned}\n")));
    let cache = scratch.root.join("ca:che");
    let output = scratch.ap_granting(
        &dir,
        &["build"],
        &[("XDG_CACHE_HOME", &cache)],
        &format!("CREDENTIALS {url}\n"),
    );
    assert_eq!(other.authorizations(), []);
    assert!(source.server.authorizations().iter().all(Option::is_none));
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let message = stderr(&output);
    assert!(
        message.contains(&format!("{}/ap contains a `:`", cache.display())),
        "{message}"
    );
}

/// Configures `source` to name a URI on `other` for its `README.md`.
fn name_packfile_uri(source: &Remote, other: &common::git_server::GitServer) {
    let blob = common::repo::run(&source.bare, &["rev-parse", "HEAD:README.md"]);
    let pack = "0".repeat(40);
    let uri = format!("{blob} {pack} {}", other.url("readme.pack"));
    // Git's server names a URI only to a client that takes its whole answer
    // in a sideband.
    for (name, value) in [
        ("uploadpack.blobPackfileUri", uri.as_str()),
        ("uploadpack.allowSidebandAll", "true"),
    ] {
        common::repo::run(&source.bare, &["config", name, value]);
    }
}

/// Fetches `source` with your configuration and a `git` that `ap` doesn't
/// run, checks that it asked `other` once, with your credentials, and
/// returns what it sent.
fn fetch_with_plain_git(
    scratch: &Scratch,
    source: &Remote,
    other: &common::git_server::GitServer,
) -> Vec<Option<String>> {
    let plain = scratch.root.join("plain.git");
    let init = ["init", "-q", "--bare", plain.to_str().unwrap()];
    common::repo::run(&scratch.root, &init);
    let output = Command::new(scratch.root.join("bin/git"))
        .arg("--git-dir")
        .arg(&plain)
        .args(["fetch", "-q", "--", &source.url, source.head()])
        .env_clear()
        .env("HOME", &scratch.home)
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_SSL_CAINFO", common::certificate(&scratch.root))
        .output()
        .unwrap();
    let asked = other.authorizations();
    assert_eq!(asked, [Some(SIGNED_IN.to_string())], "{}", stderr(&output));
    asked
}

/// A source whose server names another host as a promisor remote, which has
/// the objects that the source leaves out, gets none of your credentials
/// for that host, even when your configuration accepts it. The server sends
/// a delta without its base, which `git` would ask that host for. A `git`
/// too old to accept a remote that a server names asks it for nothing.
// spec(Sources): With them, `git` downloads nothing from another host that the source names, whatever your configuration says, so a source that leaves out objects for that host to send fails.
#[test]
fn a_source_that_names_a_promisor_remote_gets_none_of_your_credentials() {
    let scratch = Scratch::new("repo-promisor-remote");
    let (mut source, other) = private_source_and_other_host(&scratch, Access::Password(SIGNED_IN));
    append(
        &scratch.home.join(".gitconfig"),
        &format!("[promisor]\n\tacceptFromServerUrl = {}\n", other.url("*")),
    );
    for (name, value) in [
        ("remote.other.url", other.url("objects.git").as_str()),
        ("remote.other.promisor", "true"),
        ("promisor.advertise", "true"),
    ] {
        common::repo::run(&source.bare, &["config", name, value]);
    }
    // Long enough that git sends the second as a delta of the first.
    let lines: String = (0..1000).map(|line| format!("{line}\n")).collect();
    let before = source.advance(&lines);
    let after = source.advance(&format!("{lines}more\n"));
    let hook = scratch.root.join("pack-objects");
    let thin = format!(
        "cat > /dev/null\nprintf '%s\\n' {after} ^{before} |\n  \
         git --git-dir='{}/.git' pack-objects -q --revs --thin --stdout\n",
        source.work.display()
    );
    fs::write(&hook, thin).unwrap();
    fs::write(
        scratch.root.join("served/gitconfig"),
        format!("[uploadpack]\n\tpackObjectsHook = sh {}\n", hook.display()),
    )
    .unwrap();

    let url = &source.url;
    // Pinned to a commit, because `git ls-remote` outside a repository
    // crashes with this configuration.
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}@{after}\n")));
    let output = scratch.ap_granting(&dir, &["build"], &[], &format!("CREDENTIALS {url}\n"));
    assert_eq!(other.authorizations(), []);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let message = stderr(&output);
    assert!(
        message.contains(url.as_str()) && message.contains("unresolved delta"),
        "{message}"
    );
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

/// A source whose server lets `access` fetch, and a server on another host
/// that it can name, which has nothing to send. Your global git
/// configuration signs in to any host.
fn private_source_and_other_host(
    scratch: &Scratch,
    access: Access,
) -> (Remote, common::git_server::GitServer) {
    let source = Remote::serve(scratch, "secret", access);
    let empty = scratch.root.join("other");
    fs::create_dir_all(&empty).unwrap();
    let other = git_server(&empty, Access::Public);
    append(&scratch.home.join(".gitconfig"), &signed_in_header());
    (source, other)
}

/// A source that your configuration rewrites to another URL follows no
/// redirect from there either, even when your configuration follows every
/// redirect from that URL. The fetch without your credentials reads no
/// configuration, so it asks the source as the Agentfile names it.
// spec(Sources): With them, `git` follows no redirect, so they reach only the host of the source you approved them for.
#[test]
fn a_source_that_your_configuration_rewrites_follows_no_redirect() {
    let scratch = Scratch::new("repo-rewritten-redirect");
    let private = Remote::serve(&scratch, "secret", Access::Password(SIGNED_IN));
    let empty = scratch.root.join("redirects");
    fs::create_dir_all(&empty).unwrap();
    let named = git_server(&empty, Access::Private);
    let redirect = git_server(&empty, Access::Redirect(private.server.port));
    let marker = credential_helper(&scratch);
    let (from, to) = (named.url(""), redirect.url(""));
    append(
        &scratch.home.join(".gitconfig"),
        &format!(
            "[url \"{to}\"]\n\tinsteadOf = {from}\n[http \"{to}\"]\n\tfollowRedirects = true\n"
        ),
    );
    let url = named.url("secret.git");
    let pinned = format!("{url}@{}", private.head());
    for source in [&url, &pinned] {
        let dir = scratch.project("notes", &with_repo(&format!("REPO {source}\n")));
        let requests = redirect.requests();
        let output = scratch.ap_granting(&dir, &["build"], &[], &format!("CREDENTIALS {url}\n"));
        assert!(redirect.requests() > requests, "{}", stderr(&output));
        assert_eq!(private.server.authorizations(), []);
        assert!(!marker.exists(), "a credential helper ran");
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert!(
            stderr(&output).contains("because the source redirected"),
            "{}",
            stderr(&output)
        );
    }
}

// spec(Sources): A private source then uses your own git credentials: your ssh-agent and the credential helpers in your system and global git configuration.
// spec(Sources): With them, `ssh` signs in only with your ssh-agent, and reads none of your ssh configuration.
#[test]
fn a_private_ssh_source_uses_your_ssh_agent_once_you_approve_it() {
    let scratch = Scratch::new("repo-ssh-agent");
    let remote = Remote::new(&scratch, "tools");
    // An `ssh` that refuses a client that may not use an agent, as a host
    // does for a private repository, and otherwise runs git's command here.
    // It sits beside the `git` of [`Scratch::new`], on the `PATH` it has.
    let log = scratch.root.join("ssh.log");
    let ssh = scratch.root.join("bin/ssh");
    fs::write(
        &ssh,
        format!(
            "#!/bin/sh\n\
             echo \"agent=${{SSH_AUTH_SOCK:-}} $*\" >> {}\n\
             case \"$* \" in *IdentityAgent=none*) agent= ;; *) agent=$SSH_AUTH_SOCK ;; esac\n\
             if [ -z \"$agent\" ]; then echo 'git@localhost: Permission denied (publickey).' >&2; exit 255; fi\n\
             for command; do :; done\n\
             exec sh -c \"git ${{command#git-}}\"\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let socket = scratch.root.join("agent.sock");
    let env = [("SSH_AUTH_SOCK", socket.as_path())];
    let url = format!("ssh://localhost{}", remote.bare.display());
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}\n")));

    let output = scratch.ap_granting(&dir, &["build"], &env, "");
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(
        message.contains(&format!("\n  CREDENTIALS {url}\n")),
        "{message}"
    );
    let tries = fs::read_to_string(&log).unwrap();
    assert!(
        tries.lines().all(|line| line.starts_with("agent= ")),
        "{tries}"
    );

    let grant = format!("CREDENTIALS {url}\n");
    fs::remove_file(&log).unwrap();
    let output = scratch.ap_granting(&dir, &["build"], &env, &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let tries = fs::read_to_string(&log).unwrap();
    let tries: Vec<&str> = tries.lines().collect();
    assert!(tries[0].starts_with("agent= "), "{tries:?}");
    let with = format!("agent={} ", socket.display());
    let used = tries.iter().find(|line| line.starts_with(&with));
    let used = used.unwrap_or_else(|| panic!("no try used your agent: {tries:?}"));
    // Only your agent signs in, with no key file or configuration of yours.
    assert!(used.contains("IdentityFile=none"), "{used}");
    assert!(used.contains("-F /dev/null"), "{used}");
    assert!(!used.contains("IdentityAgent=none"), "{used}");
    let image = layer_image(&scratch, "notes", &format!("REPO {url}"));
    check_clone(
        &unpacked(&scratch, &image, "/home/agent/git/tools"),
        &remote.work,
        remote.head(),
    );
}

/// Adds `text` to the end of the file at `path`, which it makes if needed.
pub(super) fn append(path: &Path, text: &str) {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

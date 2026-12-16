//! Fetching a package's PKGBUILD and preparing its sources.
//!
//! Every step reports what it is doing, streams the output of the tools it
//! runs, and fails with a message that says which step failed and why.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::overlay;
use crate::package;
use crate::proc;
use crate::worker::{Env, JobError, Reporter};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrepState {
    /// Nothing on disk.
    Missing,
    /// A previous attempt did not finish; it will be redone from scratch.
    Incomplete,
    /// Sources are in place; the recipe can be cooked.
    Ready,
}

pub fn state(cache_dir: &Path, recipe: &str) -> PrepState {
    let work_root = cache_dir.join("work");
    let work_dir = work_root.join(recipe);

    if marker_path(&work_root, recipe).exists() {
        return PrepState::Incomplete;
    }

    if !work_dir.exists() {
        return PrepState::Missing;
    }

    if work_dir.join("src").is_dir() {
        PrepState::Ready
    } else {
        PrepState::Incomplete
    }
}

/// Exists while a preparation is under way (or died half way).
fn marker_path(work_root: &Path, recipe: &str) -> PathBuf {
    work_root.join(format!(".{recipe}.incomplete"))
}

/// A `git+` entry of the PKGBUILD's `source` array.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSource {
    /// Directory name below `src/` (the `name::` prefix, else the repository).
    pub name: String,
    pub url: String,
    /// `("tag", "v1.2")`, `("commit", "<sha>")`, `("branch", "main")`, ...
    pub reference: Option<(String, String)>,
}

/// Extract the git sources from `makepkg --printsrcinfo` output.
///
/// Understands `name::git+url`, architecture specific `source_x86_64 = ...`
/// entries and the `?signed` query that can follow the fragment.
pub fn parse_git_sources(srcinfo: &str) -> Vec<GitSource> {
    let mut sources = Vec::new();

    for line in srcinfo.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };

        let key = key.trim();

        if key != "source" && !key.starts_with("source_") {
            continue;
        }

        let value = value.trim().trim_matches('"');

        let (explicit_name, location) = match value.split_once("::") {
            Some((name, rest)) => (Some(name), rest),
            None => (None, value),
        };

        let Some(location) = location.strip_prefix("git+") else {
            continue;
        };

        let (url, fragment) = match location.split_once('#') {
            Some((url, fragment)) => (url, Some(fragment)),
            None => (location, None),
        };

        let url = url.split('?').next().unwrap_or(url);

        let reference = fragment
            .map(|fragment| fragment.split('?').next().unwrap_or(fragment))
            .and_then(|fragment| fragment.split_once('='))
            .map(|(kind, value)| (kind.to_owned(), value.to_owned()));

        let name = explicit_name.map(str::to_owned).unwrap_or_else(|| {
            let last = url.trim_end_matches('/').rsplit('/').next().unwrap_or(url);
            last.strip_suffix(".git").unwrap_or(last).to_owned()
        });

        sources.push(GitSource {
            name,
            url: url.to_owned(),
            reference,
        });
    }

    sources
}

pub fn load_git_sources(work_dir: &Path) -> Result<Vec<GitSource>, String> {
    let result = proc::capture(
        Command::new("makepkg")
            .arg("--printsrcinfo")
            .current_dir(work_dir),
    )
    .map_err(|error| error.to_string())?;

    if !result.success {
        return Err(format!(
            "makepkg --printsrcinfo failed: {}",
            result.error_line()
        ));
    }

    Ok(parse_git_sources(&result.stdout))
}

fn check_cancelled(cancel: &dyn Fn() -> bool) -> Result<(), JobError> {
    if cancel() {
        Err(JobError::Cancelled)
    } else {
        Ok(())
    }
}

pub fn prepare_sources(
    env: &Env,
    recipe: &str,
    reset: bool,
    rep: &Reporter,
    cancel: &dyn Fn() -> bool,
) -> Result<(), JobError> {
    let work_root = env.work_root();
    let work_dir = env.work_dir(recipe);
    let marker = marker_path(&work_root, recipe);

    let merged = env.overlay_root(recipe).join("merged");

    if overlay::is_mounted(&merged) {
        return Err(JobError::Failed(format!(
            "an overlay is still mounted at {}; leave the cook view first",
            merged.display()
        )));
    }

    rep.phase("resolving the current package version");

    let resolved = package::resolve(recipe, &env.repository_name)?;

    rep.note(&format!(
        "{} {} from the [{}] repository",
        resolved.name, resolved.version, resolved.repository
    ));

    check_cancelled(cancel)?;

    if work_dir.exists() {
        rep.phase(if reset {
            "removing the old source tree"
        } else {
            "discarding the incomplete source tree from an earlier attempt"
        });

        fs::remove_dir_all(&work_dir)
            .map_err(|error| format!("cannot remove {}: {error}", work_dir.display()))?;
    }

    fs::create_dir_all(&work_root)
        .map_err(|error| format!("cannot create {}: {error}", work_root.display()))?;

    // Until this is removed again the tree does not count as prepared, so an
    // interrupted attempt can never show up as "ready to cook".
    fs::write(&marker, &resolved.version)
        .map_err(|error| format!("cannot write {}: {error}", marker.display()))?;

    env.forget_sources(&work_dir);

    let mut fetched = HashSet::new();
    let git_sources =
        clone_and_prefetch(env, recipe, &resolved.version, rep, cancel, &mut fetched)?;

    let mut missing = BTreeSet::new();
    match makepkg(env, &work_dir, rep, cancel, &mut missing) {
        Err(error @ JobError::Failed(_)) if !missing.is_empty() => {
            let mut recovered = false;
            for sha in missing {
                for source in git_sources.iter().filter(|source| has_shallow_ref(source)) {
                    check_cancelled(cancel)?;
                    let key = (source.name.clone(), sha.clone());
                    if fetched.contains(&key) {
                        continue;
                    }
                    let cache_repo = env.cache_dir.join("git").join(&source.name);
                    if !cache_repo.is_dir() {
                        continue;
                    }
                    check_cache_origin(&cache_repo, source)?;
                    if fetch_named_commit(rep, cancel, &cache_repo, &sha)? {
                        fetched.insert(key);
                        recovered = true;
                        rep.note(&format!(
                            "{}: recovered missing Git commit {sha}",
                            source.name
                        ));
                        break;
                    }
                }
            }
            if !recovered {
                return Err(error);
            }

            rep.phase("retrying preparation from a fresh source tree");
            check_cancelled(cancel)?;
            fs::remove_dir_all(&work_dir)
                .map_err(|error| format!("cannot remove {}: {error}", work_dir.display()))?;
            env.forget_sources(&work_dir);
            clone_and_prefetch(env, recipe, &resolved.version, rep, cancel, &mut fetched)?;
            // Only the first attempt can trigger a retry.
            makepkg(env, &work_dir, rep, cancel, &mut BTreeSet::new())?;
        }
        result => result?,
    }

    fs::remove_file(&marker)
        .map_err(|error| format!("cannot remove {}: {error}", marker.display()))?;

    Ok(())
}

type FetchedCommits = HashSet<(String, String)>;

fn clone_and_prefetch(
    env: &Env,
    recipe: &str,
    version: &str,
    rep: &Reporter,
    cancel: &dyn Fn() -> bool,
    fetched: &mut FetchedCommits,
) -> Result<Vec<GitSource>, JobError> {
    let work_dir = env.work_dir(recipe);
    rep.phase("cloning the PKGBUILD repository (pkgctl)");
    rep.run(
        "pkgctl repo clone",
        Command::new("pkgctl")
            .args([
                "repo",
                "clone",
                "--protocol",
                "https",
                "--switch",
                version,
                recipe,
            ])
            .current_dir(env.work_root()),
        cancel,
    )
    .map_err(|error| hint_missing(error, "pkgctl", "devtools"))?;
    check_cancelled(cancel)?;

    rep.phase("reading the source list (.SRCINFO)");
    let git_sources = load_git_sources(&work_dir)?;
    if git_sources.is_empty() {
        rep.note("no git+ sources found; patches cannot be applied to this package");
    }

    let mut named = BTreeSet::new();
    if git_sources.iter().any(has_shallow_ref) {
        let path = work_dir.join("PKGBUILD");
        match fs::read_to_string(&path) {
            Ok(contents) => {
                let (commits, abbreviated) = named_git_commits(&contents);
                named = commits;
                if abbreviated {
                    rep.note(
                        "abbreviated Git commits cannot be fetched by hash; use full commit IDs",
                    );
                }
            }
            Err(error) => rep.note(&format!("cannot scan {}: {error}", path.display())),
        }
    }

    named.retain(|sha| !fetched.iter().any(|(_, existing)| existing == sha));
    for source in &git_sources {
        check_cancelled(cancel)?;
        prefetch_git_source(
            rep,
            cancel,
            &env.cache_dir,
            &work_dir,
            source,
            &mut named,
            fetched,
        )?;
    }
    Ok(git_sources)
}

fn makepkg(
    env: &Env,
    work_dir: &Path,
    rep: &Reporter,
    cancel: &dyn Fn() -> bool,
    missing: &mut BTreeSet<String>,
) -> Result<(), JobError> {
    check_cancelled(cancel)?;
    rep.phase("downloading and extracting sources (makepkg -o)");
    rep.run_observing(
        "makepkg",
        Command::new("makepkg")
            .args(["-sfo", "--noconfirm", "--holdver"])
            .env("SRCDEST", env.cache_dir.join("git"))
            .current_dir(work_dir),
        cancel,
        |line| {
            if let Some(sha) = missing_git_commit(line) {
                missing.insert(sha);
            }
        },
    )
}

fn has_shallow_ref(source: &GitSource) -> bool {
    source
        .reference
        .as_ref()
        .is_some_and(|(kind, _)| kind == "tag" || kind == "commit")
}

fn full_hash(word: &str) -> bool {
    matches!(word.len(), 40 | 64) && word.bytes().all(|b| b.is_ascii_hexdigit())
}

fn missing_git_commit(line: &str) -> Option<String> {
    let line = line.trim();
    let word = line
        .strip_prefix("fatal: bad object ")
        .or_else(|| line.strip_prefix("fatal: bad revision "))?
        .trim()
        .trim_matches(['\'', '"']);
    full_hash(word).then(|| word.to_ascii_lowercase())
}

/// A conservative literal scanner, not a shell evaluator. Split commands
/// outside quotes and ignore shell comments, including hashes after them.
fn named_git_commits(script: &str) -> (BTreeSet<String>, bool) {
    fn inspect(words: &[String], found: &mut BTreeSet<String>, abbreviated: &mut bool) {
        let mut args = words.iter().map(String::as_str).peekable();
        while matches!(
            args.peek(),
            Some(&("if" | "then" | "elif" | "else" | "do" | "!" | "command"))
        ) {
            args.next();
        }
        if args.next() != Some("git") {
            return;
        }
        let mut command = args.next();
        while matches!(command, Some("-C" | "-c" | "--git-dir" | "--work-tree")) {
            args.next();
            command = args.next();
        }
        if !matches!(
            command,
            Some("cherry-pick" | "revert" | "show" | "diff" | "merge" | "checkout")
        ) {
            return;
        }
        for word in args.take_while(|word| *word != "--") {
            if full_hash(word) {
                found.insert(word.to_ascii_lowercase());
            } else if (7..40).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_hexdigit()) {
                *abbreviated = true;
            }
        }
    }

    let mut found = BTreeSet::new();
    let mut abbreviated = false;
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut comment = false;
    let mut chars = script.chars().peekable();
    while let Some(c) = chars.next() {
        if comment {
            if c != '\n' {
                continue;
            }
            comment = false;
        }
        if c == '\\' && quote != Some('\'') {
            if let Some(next) = chars.next()
                && next != '\n'
            {
                word.push(next);
            }
        } else if let Some(open) = quote {
            if c == open {
                quote = None;
            } else {
                word.push(c);
            }
        } else if matches!(c, '\'' | '"') {
            quote = Some(c);
        } else if c == '#' && word.is_empty() {
            comment = true;
        } else if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '{' | '}') {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            if c == '\n' || !c.is_whitespace() {
                inspect(&words, &mut found, &mut abbreviated);
                words.clear();
            }
        } else {
            word.push(c);
        }
    }
    if quote.is_none() {
        if !word.is_empty() {
            words.push(word);
        }
        inspect(&words, &mut found, &mut abbreviated);
    }
    (found, abbreviated)
}

fn hint_missing(error: JobError, _program: &str, package: &str) -> JobError {
    match error {
        JobError::Failed(message) if message.contains("was not found in PATH") => {
            JobError::Failed(format!("{message} (install the '{package}' package)"))
        }
        other => other,
    }
}

/// Shallow-fetch a tag or commit into the layout makepkg expects, so makepkg
/// does not clone the whole history.
///
/// This is an optimisation: when it cannot be done (branch sources, servers
/// that refuse fetching by commit, ...) the partial result is removed and
/// makepkg fetches the source itself.
fn prefetch_git_source(
    rep: &Reporter,
    cancel: &dyn Fn() -> bool,
    cache_dir: &Path,
    work_dir: &Path,
    source: &GitSource,
    named: &mut BTreeSet<String>,
    fetched: &mut FetchedCommits,
) -> Result<(), JobError> {
    let Some((kind, revision)) = &source.reference else {
        rep.note(&format!(
            "{}: no tag or commit given; makepkg will fetch it",
            source.name
        ));
        return Ok(());
    };

    if kind != "tag" && kind != "commit" {
        rep.note(&format!(
            "{}: {kind} sources are fetched by makepkg",
            source.name
        ));
        return Ok(());
    }

    let cache_repo = cache_dir.join("git").join(&source.name);
    let checkout = work_dir.join("src").join(&source.name);

    if checkout.exists() {
        return Ok(());
    }

    check_cache_origin(&cache_repo, source)?;

    rep.phase(&format!("fetching {} {revision} (shallow)", source.name));

    let result = shallow_fetch(
        rep,
        cancel,
        &cache_repo,
        &checkout,
        source,
        kind,
        revision,
        named,
        fetched,
    );

    match result {
        Ok(()) => Ok(()),

        Err(JobError::Cancelled) => Err(JobError::Cancelled),

        Err(JobError::Failed(message)) => {
            rep.note(&format!(
                "shallow fetch of {} failed ({message}); makepkg will fetch it instead",
                source.name
            ));

            // The bare cache is persistent: a failed fetch must not destroy
            // previously downloaded Git objects. Only discard the checkout.
            let _ = fs::remove_dir_all(&checkout);

            Ok(())
        }
    }
}

fn check_cache_origin(cache_repo: &Path, source: &GitSource) -> Result<(), JobError> {
    // A persistent cache must never be reused for a different repository.
    // Treat identity problems as fatal instead of silently falling back.
    if cache_repo.exists() {
        let output = Command::new("git")
            .arg("-C")
            .arg(&cache_repo)
            .args(["remote", "get-url", "origin"])
            .output()
            .map_err(|error| {
                JobError::Failed(format!(
                    "cannot inspect Git cache {}: {error}",
                    cache_repo.display()
                ))
            })?;

        if !output.status.success() {
            return Err(JobError::Failed(format!(
                "Git cache {} has no readable origin; inspect or remove it manually",
                cache_repo.display()
            )));
        }

        let actual_url = String::from_utf8_lossy(&output.stdout).trim().to_owned();

        if actual_url != source.url {
            return Err(JobError::Failed(format!(
                "Git cache identity mismatch for {}: expected {}, found {}; refusing to reuse it",
                source.name, source.url, actual_url
            )));
        }
    }
    Ok(())
}

fn fetch_named_commit(
    rep: &Reporter,
    cancel: &dyn Fn() -> bool,
    cache_repo: &Path,
    sha: &str,
) -> Result<bool, JobError> {
    check_cancelled(cancel)?;
    let refspec = format!("{sha}:refs/tags/pot-keep/{sha}");
    match rep.run(
        "git fetch named commit",
        Command::new("git").arg("-C").arg(cache_repo).args([
            "fetch",
            "--depth=2",
            "--no-tags",
            "origin",
            &refspec,
        ]),
        cancel,
    ) {
        Ok(()) => Ok(true),
        Err(JobError::Cancelled) => Err(JobError::Cancelled),
        Err(JobError::Failed(error)) => {
            rep.note(&format!("could not prefetch {sha}: {error}"));
            Ok(false)
        }
    }
}

fn shallow_fetch(
    rep: &Reporter,
    cancel: &dyn Fn() -> bool,
    cache_repo: &Path,
    checkout: &Path,
    source: &GitSource,
    kind: &str,
    revision: &str,
    named: &mut BTreeSet<String>,
    fetched: &mut FetchedCommits,
) -> Result<(), JobError> {
    if !cache_repo.exists() {
        if let Some(parent) = cache_repo.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        }

        rep.run(
            "git init",
            Command::new("git").args(["init", "--bare"]).arg(cache_repo),
            cancel,
        )?;

        rep.run(
            "git remote add",
            Command::new("git").arg("-C").arg(cache_repo).args([
                "remote",
                "add",
                "origin",
                &source.url,
            ]),
            cancel,
        )?;
    }

    let refspec = if kind == "tag" {
        format!("refs/tags/{revision}:refs/tags/{revision}")
    } else {
        // A commit is not a ref name; fetch it into a branch of our own.
        format!("{revision}:refs/heads/pot-{revision}")
    };

    rep.run(
        "git fetch",
        Command::new("git").arg("-C").arg(cache_repo).args([
            "fetch",
            "--depth=1",
            "origin",
            &refspec,
        ]),
        cancel,
    )?;

    // The cache is shallow, so clone transfers only reachable objects.
    // A keep tag brings the commit and its parents into makepkg's checkout.
    for sha in std::mem::take(named) {
        if fetch_named_commit(rep, cancel, cache_repo, &sha)? {
            fetched.insert((source.name.clone(), sha));
        } else {
            named.insert(sha);
        }
    }

    rep.run(
        "git clone",
        Command::new("git")
            .args(["clone", "--no-checkout"])
            .arg(cache_repo)
            .arg(checkout),
        cancel,
    )?;

    rep.run(
        "git checkout",
        Command::new("git")
            .arg("-C")
            .arg(checkout)
            .args(["checkout", "--detach", revision]),
        cancel,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(kind: &str, value: &str) -> Option<(String, String)> {
        Some((kind.to_owned(), value.to_owned()))
    }

    #[test]
    fn parses_plain_git_sources() {
        let srcinfo = "\
pkgbase = nautilus
\tpkgver = 47.1
\tsource = git+https://gitlab.gnome.org/GNOME/nautilus.git#tag=47.1
\tsource = fix.patch
";

        assert_eq!(
            parse_git_sources(srcinfo),
            vec![GitSource {
                name: "nautilus".to_owned(),
                url: "https://gitlab.gnome.org/GNOME/nautilus.git".to_owned(),
                reference: reference("tag", "47.1"),
            }]
        );
    }

    #[test]
    fn parses_named_arch_specific_and_signed_sources() {
        let srcinfo = "\
\tsource = foo::git+https://example.org/x/foo-upstream.git#commit=abc123?signed
\tsource_x86_64 = git+https://example.org/bar.git?signed#tag=v2.0?signed
\tsource = git+https://example.org/baz
\tsource = https://example.org/not-git.tar.gz
";

        assert_eq!(
            parse_git_sources(srcinfo),
            vec![
                GitSource {
                    name: "foo".to_owned(),
                    url: "https://example.org/x/foo-upstream.git".to_owned(),
                    reference: reference("commit", "abc123"),
                },
                GitSource {
                    name: "bar".to_owned(),
                    url: "https://example.org/bar.git".to_owned(),
                    reference: reference("tag", "v2.0"),
                },
                GitSource {
                    name: "baz".to_owned(),
                    url: "https://example.org/baz".to_owned(),
                    reference: None,
                },
            ]
        );
    }

    const PICK: &str = "cea90be39d263e388003a07d125b469c0803d55c";
    const REVERT: &str = "a44041b9103d58ec1fae5b52fbe8a996db893c10";
    const CHECKSUM: &str = "2222222222222222222222222222222222222222";
    const FRAGMENT: &str = "3333333333333333333333333333333333333333";
    const SHA256: &str = "4444444444444444444444444444444444444444444444444444444444444444";

    #[test]
    fn scans_literal_commit_arguments_only() {
        let script = format!(
            "sha1sums=('{CHECKSUM}')\nsource=('foo::git+https://example.org/foo#commit={FRAGMENT}')\n\
             prepare() {{\n  cd foo\n  git cherry-pick -n {PICK} # {CHECKSUM}\n\
             git revert -m1 '{REVERT}'; git show {PICK}\n\
             git -C foo diff \\\n    \"{SHA256}\"\n\
             git show abc1234\n  # git checkout {FRAGMENT}\n\
             echo 'git revert {CHECKSUM}'\n  git diff -- {FRAGMENT}\n}}\n"
        );
        let (found, abbreviated) = named_git_commits(&script);
        assert!(abbreviated);
        assert_eq!(
            found,
            [PICK, REVERT, SHA256]
                .into_iter()
                .map(str::to_owned)
                .collect()
        );
    }

    #[test]
    fn only_full_hashes_from_known_git_errors_trigger_retry() {
        assert_eq!(
            missing_git_commit(&format!("fatal: bad object {PICK}")),
            Some(PICK.to_owned())
        );
        assert_eq!(
            missing_git_commit(&format!("fatal: bad revision '{SHA256}'")),
            Some(SHA256.to_owned())
        );
        for line in [
            "fatal: bad object abc1234",
            "fatal: bad revision 'HEAD'",
            "fatal: ambiguous argument 'HEAD'",
            "==> ERROR: A failure occurred in prepare().",
        ] {
            assert_eq!(missing_git_commit(line), None);
        }
        assert_eq!(
            missing_git_commit(&format!("note: fatal: bad object {PICK}")),
            None
        );
    }

    #[test]
    fn shallow_checkout_can_cherry_pick_a_kept_commit() {
        fn git(dir: &Path, args: &[&str]) -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        }

        let root = std::env::temp_dir().join(format!("pot-named-commit-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        // Remove only our fixture, including if an assertion fails.
        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _scratch = Scratch(root.clone());
        let upstream = root.join("upstream");
        fs::create_dir(&upstream).unwrap();
        git(&upstream, &["init", "--object-format=sha1", "-b", "main"]);
        git(&upstream, &["config", "user.name", "Pot Test"]);
        git(
            &upstream,
            &["config", "user.email", "pot-test@example.invalid"],
        );
        git(
            &upstream,
            &["commit", "--allow-empty", "-m", "tagged version"],
        );
        git(&upstream, &["tag", "v1"]);
        // Leave the cherry-pick's parent outside the original depth-1 checkout.
        git(
            &upstream,
            &["commit", "--allow-empty", "-m", "backport parent"],
        );
        fs::write(upstream.join("backport"), "fixed\n").unwrap();
        git(&upstream, &["add", "backport"]);
        git(&upstream, &["commit", "-m", "backport"]);
        let sha = git(&upstream, &["rev-parse", "HEAD"]);
        let parent = git(&upstream, &["rev-parse", "HEAD^"]);

        let (events, _rx) = std::sync::mpsc::channel();
        let reporter = Reporter::new(events, 0, &root.join("log"), "Git fixture");
        let source = GitSource {
            name: "fixture".into(),
            url: format!("file://{}", upstream.display()),
            reference: reference("tag", "v1"),
        };
        let cache = root.join("cache");
        let old = root.join("old");
        let fixed = root.join("fixed");
        let mut fetched = HashSet::new();
        shallow_fetch(
            &reporter,
            &|| false,
            &cache,
            &old,
            &source,
            "tag",
            "v1",
            &mut BTreeSet::new(),
            &mut fetched,
        )
        .unwrap();
        let missing = Command::new("git")
            .arg("-C")
            .arg(&old)
            .args(["cat-file", "-e", &sha])
            .output()
            .unwrap();
        assert!(
            !missing.status.success(),
            "the depth-1 checkout already has the backport"
        );

        shallow_fetch(
            &reporter,
            &|| false,
            &cache,
            &fixed,
            &source,
            "tag",
            "v1",
            &mut BTreeSet::from([sha.clone()]),
            &mut fetched,
        )
        .unwrap();
        assert!(fetched.contains(&(source.name.clone(), sha.clone())));
        assert_eq!(
            git(&fixed, &["rev-parse", &format!("refs/tags/pot-keep/{sha}")]),
            sha
        );
        git(&fixed, &["cat-file", "-e", &parent]);
        git(
            &fixed,
            &[
                "-c",
                "user.name=Pot Test",
                "-c",
                "user.email=pot-test@example.invalid",
                "cherry-pick",
                "-n",
                &sha,
            ],
        );
        assert_eq!(
            fs::read_to_string(fixed.join("backport")).unwrap(),
            "fixed\n"
        );
    }

    #[test]
    fn state_follows_the_files_on_disk() {
        let cache = std::env::temp_dir().join(format!("pot-prepare-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&cache);

        assert_eq!(state(&cache, "pkg"), PrepState::Missing);

        fs::create_dir_all(cache.join("work/pkg")).unwrap();
        assert_eq!(state(&cache, "pkg"), PrepState::Incomplete);

        fs::create_dir_all(cache.join("work/pkg/src")).unwrap();
        assert_eq!(state(&cache, "pkg"), PrepState::Ready);

        fs::write(cache.join("work/.pkg.incomplete"), "1.0-1").unwrap();
        assert_eq!(state(&cache, "pkg"), PrepState::Incomplete);

        fs::remove_dir_all(cache).unwrap();
    }
}

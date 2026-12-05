//! The "before" side of a rollup delta: a git revision's source files,
//! written out so the same walk that reads the working tree can read
//! them.
//!
//! A rollup is a whole-tree figure, so its before side needs every
//! source file the revision held under the analyzed roots, not only the
//! ones a diff names — and the clone counts need them as files on disk,
//! since similarity clusters across files. The tree is laid out at its
//! repository-relative paths under a temporary directory, which keeps
//! display paths, `--exclude` globs and test-path detection spelled the
//! same on both sides.
//!
//! Nothing here writes to the repository: `git ls-tree` lists the
//! revision and `git cat-file --batch` streams the blobs.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::super::{AnalyzeRoots, AnalyzerError, SourceLang};

/// Ignore files are materialized alongside the sources so the walk
/// drops the same tracked-but-ignored files on both sides.
const IGNORE_FILES: &[&str] = &[".gitignore", ".ignore"];

/// A revision's sources on disk. The directory is removed on drop.
#[derive(Debug)]
pub(super) struct BaseTree {
    roots: AnalyzeRoots,
    _dir: ScratchDir,
}

/// A private directory under the system temp dir, removed on drop.
///
/// Written out rather than taken from `tempfile`, which is a test-only
/// dependency here: as a runtime one it brings a second `getrandom`
/// line into the shipped binary's graph.
#[derive(Debug)]
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn create() -> Result<Self, AnalyzerError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.subsec_nanos());
        let mut last = None;
        // `create` refuses a path that already exists, so a name another
        // process holds (or planted) is skipped rather than reused.
        for _ in 0..16 {
            let name = format!(
                "agent-lens-base-{}-{nanos}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            );
            let path = std::env::temp_dir().join(name);
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(source) => last = Some(source),
            }
        }
        Err(AnalyzerError::Io {
            path: std::env::temp_dir(),
            source: last.unwrap_or_else(|| std::io::Error::other("no scratch directory")),
        })
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!(path = %self.0.display(), %error, "failed to remove scratch directory");
        }
    }
}

impl BaseTree {
    /// The analyzed roots as they sit inside the materialized tree.
    pub(super) fn roots(&self) -> &AnalyzeRoots {
        &self.roots
    }
}

/// clap `value_parser` for `--base`: git reads a leading `-` as an
/// option, so an option-shaped revision is refused at parse time.
pub fn parse_base_rev(rev: &str) -> Result<String, String> {
    validate_base_rev(rev)?;
    Ok(rev.to_owned())
}

fn validate_base_rev(rev: &str) -> Result<(), String> {
    crate::analyze::diff::validate_git_revision_arg(rev, "revision", "HEAD~1")
}

fn base_error(rev: &str, message: impl Into<String>) -> AnalyzerError {
    AnalyzerError::RollupBase {
        rev: rev.to_owned(),
        message: message.into(),
    }
}

/// Write `rev`'s source files under `roots` to a temporary directory.
pub(super) fn materialize(roots: &AnalyzeRoots, rev: &str) -> Result<BaseTree, AnalyzerError> {
    validate_base_rev(rev).map_err(|message| base_error(rev, message))?;
    let canonical: Vec<PathBuf> = roots
        .paths()
        .iter()
        .map(|root| canonicalize(root))
        .collect::<Result<_, _>>()?;
    let repo_root = canonical
        .first()
        .and_then(|root| crate::paths::git_repo_root(root))
        .ok_or_else(|| base_error(rev, "the analyzed path is not inside a git working tree"))?;
    let relative: Vec<PathBuf> = canonical
        .iter()
        .map(|root| {
            root.strip_prefix(&repo_root)
                .map(Path::to_path_buf)
                .map_err(|_| base_error(rev, "the analyzed paths span more than one repository"))
        })
        .collect::<Result<_, _>>()?;

    let listing = git(
        &repo_root,
        rev,
        &["ls-tree", "-r", "-z", "--full-tree", rev],
    )?;
    let blobs: Vec<TreeBlob> = parse_listing(&listing)
        .filter(|blob| wanted(Path::new(&blob.path), &relative))
        .collect();

    let dir = ScratchDir::create()?;
    // The walk honors `.gitignore` only inside a repository, and it
    // recognises one by this entry.
    create_dir(&dir.path().join(".git"))?;
    write_blobs(&repo_root, rev, &blobs, dir.path())?;

    let mut before_roots = Vec::with_capacity(relative.len());
    for (rel, after) in relative.iter().zip(&canonical) {
        let before = dir.path().join(rel);
        // A root the revision did not have yet is an empty one, so the
        // delta reads as "everything here was added" rather than failing.
        if !before.exists() {
            if after.is_dir() {
                create_dir(&before)?;
            } else {
                write_file(&before, b"")?;
            }
        }
        before_roots.push(before);
    }
    Ok(BaseTree {
        roots: AnalyzeRoots::new(before_roots),
        _dir: dir,
    })
}

/// One blob of a `git ls-tree` listing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TreeBlob {
    oid: String,
    path: String,
}

/// The regular-file blobs of a `git ls-tree -r -z` listing. Each entry
/// is `<mode> <type> <oid>\t<path>`; symlinks and submodules are left
/// out, as the working-tree walk reads neither as a source file.
fn parse_listing(listing: &[u8]) -> impl Iterator<Item = TreeBlob> + '_ {
    listing
        .split(|byte| *byte == 0)
        .filter_map(|entry| std::str::from_utf8(entry).ok())
        .filter_map(|entry| {
            let (meta, path) = entry.split_once('\t')?;
            let mut fields = meta.split(' ');
            let (mode, kind, oid) = (fields.next()?, fields.next()?, fields.next()?);
            (kind == "blob" && mode != "120000").then(|| TreeBlob {
                oid: oid.to_owned(),
                path: path.to_owned(),
            })
        })
}

/// Whether the before side needs `path` on disk: a supported source
/// file under one of the analyzed roots, or an ignore file anywhere —
/// one above a root still decides what the walk below it skips.
fn wanted(path: &Path, roots: &[PathBuf]) -> bool {
    let is_ignore_file = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| IGNORE_FILES.contains(&name));
    is_ignore_file
        || (SourceLang::from_path(path).is_some()
            && roots.iter().any(|root| path.starts_with(root)))
}

/// Stream `blobs` out of the object database into `dest`.
fn write_blobs(
    repo_root: &Path,
    rev: &str,
    blobs: &[TreeBlob],
    dest: &Path,
) -> Result<(), AnalyzerError> {
    if blobs.is_empty() {
        return Ok(());
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| base_error(rev, format!("failed to run git: {e}")))?;
    let ids: String = blobs.iter().map(|blob| format!("{}\n", blob.oid)).collect();
    let stdin = child.stdin.take();
    // The object ids are written from a second thread: git answers each
    // one as it reads it, and with both pipes full a single thread
    // would wait on its own write forever. Dropping the pipe when the
    // write returns is what tells git the list is complete; a failed
    // write shows up below as a missing answer.
    let output = std::thread::scope(|scope| {
        scope.spawn(move || stdin.map(|mut pipe| pipe.write_all(ids.as_bytes())));
        child.wait_with_output()
    })
    .map_err(|e| base_error(rev, format!("failed to read git output: {e}")))?;

    let mut rest = output.stdout.as_slice();
    for blob in blobs {
        let (content, tail) = next_object(rest)
            .ok_or_else(|| base_error(rev, format!("git returned no content for {}", blob.path)))?;
        write_file(&dest.join(&blob.path), content)?;
        rest = tail;
    }
    Ok(())
}

/// Split one `cat-file --batch` answer off the front of `stream`:
/// a `<oid> <type> <size>` line, `size` bytes, and a newline.
fn next_object(stream: &[u8]) -> Option<(&[u8], &[u8])> {
    let header_end = stream.iter().position(|byte| *byte == b'\n')?;
    let header = std::str::from_utf8(&stream[..header_end]).ok()?;
    let size: usize = header.rsplit(' ').next()?.parse().ok()?;
    let body = stream.get(header_end + 1..)?;
    let content = body.get(..size)?;
    Some((content, body.get(size + 1..).unwrap_or_default()))
}

/// Stdout of one `git` invocation under `repo_root`.
fn git(repo_root: &Path, rev: &str, args: &[&str]) -> Result<Vec<u8>, AnalyzerError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .output()
        .map_err(|e| base_error(rev, format!("failed to run git: {e}")))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(base_error(
            rev,
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ))
    }
}

fn canonicalize(path: &Path) -> Result<PathBuf, AnalyzerError> {
    std::fs::canonicalize(path).map_err(|_| AnalyzerError::PathNotFound {
        path: path.to_path_buf(),
    })
}

fn create_dir(path: &Path) -> Result<(), AnalyzerError> {
    std::fs::create_dir_all(path).map_err(|source| AnalyzerError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn write_file(path: &Path, content: &[u8]) -> Result<(), AnalyzerError> {
    if let Some(parent) = path.parent() {
        create_dir(parent)?;
    }
    std::fs::write(path, content).map_err(|source| AnalyzerError::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{run_git, write_file as write_fixture};
    use rstest::rstest;

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q"]);
        dir
    }

    fn commit(dir: &Path, message: &str) {
        run_git(dir, &["add", "-A"]);
        run_git(dir, &["commit", "-q", "-m", message]);
    }

    fn files_under(root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.push(crate::analyze::relative_display_path(&path, root));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn materializes_the_revision_not_the_working_tree() {
        let dir = repo();
        write_fixture(dir.path(), "src/a.rs", "fn old() {}\n");
        write_fixture(dir.path(), "src/notes.txt", "not source\n");
        write_fixture(dir.path(), "other/b.rs", "fn b() {}\n");
        write_fixture(dir.path(), ".gitignore", "target\n");
        commit(dir.path(), "init");
        write_fixture(dir.path(), "src/a.rs", "fn new() {}\n");
        write_fixture(dir.path(), "src/added.rs", "fn added() {}\n");

        let roots = AnalyzeRoots::from(dir.path().join("src"));
        let tree = materialize(&roots, "HEAD").unwrap();
        let root = tree.roots().single().unwrap();
        assert!(root.ends_with("src"));
        assert_eq!(files_under(root), ["a.rs"]);
        assert_eq!(
            std::fs::read_to_string(root.join("a.rs")).unwrap(),
            "fn old() {}\n"
        );
        // Ignore files come along even from above the root; sources
        // outside it do not.
        let top = root.parent().unwrap();
        assert!(top.join(".gitignore").is_file());
        assert!(!top.join("other").exists());
    }

    #[test]
    fn a_root_absent_from_the_revision_is_empty() {
        let dir = repo();
        write_fixture(dir.path(), "a.rs", "fn a() {}\n");
        commit(dir.path(), "init");
        write_fixture(dir.path(), "fresh/b.rs", "fn b() {}\n");
        let new_file = write_fixture(dir.path(), "solo.rs", "fn s() {}\n");

        let tree = materialize(&AnalyzeRoots::from(dir.path().join("fresh")), "HEAD").unwrap();
        assert!(files_under(tree.roots().single().unwrap()).is_empty());

        let tree = materialize(&AnalyzeRoots::from(&new_file), "HEAD").unwrap();
        let before = tree.roots().single().unwrap();
        assert_eq!(std::fs::read_to_string(before).unwrap(), "");
    }

    #[test]
    fn many_blobs_survive_the_batch_pipe() {
        // Enough object ids and content to fill both pipe buffers.
        let dir = repo();
        let body = "fn f() { let _x = 1; }\n".repeat(200);
        for i in 0..400 {
            write_fixture(dir.path(), &format!("m{i}.rs"), &format!("// {i}\n{body}"));
        }
        commit(dir.path(), "init");
        let tree = materialize(&AnalyzeRoots::from(dir.path()), "HEAD").unwrap();
        let root = tree.roots().single().unwrap();
        assert_eq!(files_under(root).len(), 400);
        assert_eq!(
            std::fs::read_to_string(root.join("m399.rs")).unwrap(),
            format!("// 399\n{body}")
        );
    }

    #[rstest]
    #[case::unknown_revision("no-such-rev")]
    #[case::option_shaped("--output=/tmp/x")]
    #[case::blank(" ")]
    fn an_unreadable_revision_is_an_error(#[case] rev: &str) {
        let dir = repo();
        write_fixture(dir.path(), "a.rs", "fn a() {}\n");
        commit(dir.path(), "init");
        let err = materialize(&AnalyzeRoots::from(dir.path()), rev).unwrap_err();
        assert!(
            matches!(&err, AnalyzerError::RollupBase { rev: named, .. } if named == rev),
            "{err:?}"
        );
    }

    #[test]
    fn outside_a_repository_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        write_fixture(dir.path(), "a.rs", "fn a() {}\n");
        let err = materialize(&AnalyzeRoots::from(dir.path()), "HEAD").unwrap_err();
        assert!(
            err.to_string().contains("not inside a git working tree"),
            "{err}"
        );
    }

    #[test]
    fn the_materialized_tree_is_removed_on_drop() {
        let dir = repo();
        write_fixture(dir.path(), "a.rs", "fn a() {}\n");
        commit(dir.path(), "init");
        let tree = materialize(&AnalyzeRoots::from(dir.path()), "HEAD").unwrap();
        let root = tree.roots().single().unwrap().to_path_buf();
        assert!(root.join("a.rs").is_file());
        drop(tree);
        assert!(!root.exists());
    }

    #[test]
    fn scratch_directories_are_distinct() {
        let (a, b) = (ScratchDir::create().unwrap(), ScratchDir::create().unwrap());
        assert_ne!(a.path(), b.path());
        assert!(a.path().is_dir() && b.path().is_dir());
    }

    #[test]
    fn parse_listing_keeps_regular_blobs_only() {
        let listing = b"100644 blob aaa\tsrc/a.rs\0\
                        120000 blob bbb\tlink.rs\0\
                        160000 commit ccc\tvendor/sub\0\
                        100755 blob ddd\twith space.py\0";
        let blobs: Vec<TreeBlob> = parse_listing(listing).collect();
        assert_eq!(
            blobs,
            [
                TreeBlob {
                    oid: "aaa".to_owned(),
                    path: "src/a.rs".to_owned()
                },
                TreeBlob {
                    oid: "ddd".to_owned(),
                    path: "with space.py".to_owned()
                },
            ]
        );
    }

    #[rstest]
    #[case::source_under_root("src/a.rs", true)]
    #[case::source_outside_root("lib/a.rs", false)]
    #[case::root_name_is_only_a_prefix("srcs/a.rs", false)]
    #[case::not_source("src/readme.md", false)]
    #[case::ignore_file_above_root(".gitignore", true)]
    #[case::ignore_file_elsewhere("lib/.ignore", true)]
    fn wanted_selects_sources_under_roots_and_ignore_files(
        #[case] path: &str,
        #[case] expected: bool,
    ) {
        assert_eq!(wanted(Path::new(path), &[PathBuf::from("src")]), expected);
    }

    #[test]
    fn next_object_splits_consecutive_answers() {
        let stream = b"aaa blob 3\nabc\nbbb blob 0\n\nccc blob 2\nxy\n";
        let (first, rest) = next_object(stream).unwrap();
        assert_eq!(first, b"abc");
        let (second, rest) = next_object(rest).unwrap();
        assert_eq!(second, b"");
        let (third, rest) = next_object(rest).unwrap();
        assert_eq!(third, b"xy");
        assert!(rest.is_empty());
        assert!(next_object(b"aaa missing\n").is_none());
    }
}

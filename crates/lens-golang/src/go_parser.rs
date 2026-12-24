//! Second opinion from the Go toolchain's own `go/parser` on files
//! tree-sitter-go rejects.
//!
//! The grammar lags the language: Go 1.27's `new(expr)` and generic
//! methods do not parse (issue #494). `mask.go`, started through `go run`
//! on the first such file and reused for the rest, parses it with `go/parser` and overwrites just those
//! constructs with same-length text the grammar accepts. The masked text
//! is only ever used to build the tree; the extractors keep reading names
//! from the original source, whose byte offsets are identical.
//!
//! Only files that already failed to parse get here, so a tree-sitter-go
//! release that covers the syntax retires this module by itself.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

/// Environment variable naming the `go` executable to run.
const GO_BIN_ENV: &str = "AGENT_LENS_GO";

const MASK_PROGRAM: &str = include_str!("mask.go");

#[derive(Debug, thiserror::Error)]
enum MaskError {
    #[error(
        "go toolchain not found (`{0}`): Go files using syntax newer than the bundled grammar \
         cannot be analyzed; install Go or set {GO_BIN_ENV}"
    )]
    NotInstalled(String),
    /// The helper did not start, build, or answer.
    #[error("go/parser helper failed: {0}")]
    Io(#[from] std::io::Error),
    /// `go/parser` rejected the source; the helper is fine.
    #[error("go/parser: {0}")]
    Rejected(String),
    #[error("go/parser helper: the masked source does not line up with the original")]
    Misaligned,
}

/// `source` with the syntax tree-sitter-go lacks masked out, or `None`
/// when that would not help: `go/parser` rejects the file too, it holds
/// nothing to mask, or there is no working Go toolchain.
///
/// Memoised per source text for the life of the process, since every
/// extractor asks for the same file.
pub(crate) fn mask_unsupported_syntax(source: &str) -> Option<String> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    static HELPER: OnceLock<Mutex<Option<Helper>>> = OnceLock::new();

    let cache = CACHE.get_or_init(Mutex::default);
    if let Some(hit) = lock(cache).get(source) {
        return hit.clone();
    }
    let helper = HELPER.get_or_init(|| {
        let bin = std::env::var(GO_BIN_ENV).unwrap_or_else(|_| "go".to_owned());
        let started = Helper::start(&bin).inspect_err(|error| tracing::warn!("{error}"));
        Mutex::new(started.ok())
    });
    let masked = ask(&mut lock(helper), source);
    lock(cache).insert(source.to_owned(), masked.clone());
    masked
}

/// Mask `source` through `helper`, dropping a helper that stopped
/// answering so that its failure is reported once and not retried.
fn ask(helper: &mut Option<Helper>, source: &str) -> Option<String> {
    match helper.as_mut()?.mask(source) {
        Ok(masked) => (masked != source).then_some(masked),
        Err(error @ MaskError::Rejected(_)) => {
            tracing::debug!("{error}");
            None
        }
        Err(error) => {
            tracing::warn!("{error}");
            *helper = None;
            None
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A running `mask.go`. It exits when its stdin closes, which happens at
/// the latest when this process ends.
struct Helper {
    stdin: ChildStdin,
    stdout: ChildStdout,
    /// Holds `mask.go` until the first reply shows that `go run` has
    /// compiled it. Not kept longer: a helper in a `static` is never
    /// dropped, which would leave the directory behind.
    scratch: Option<ScratchDir>,
}

impl Helper {
    fn start(bin: &str) -> Result<Self, MaskError> {
        let scratch = ScratchDir::create_in(&std::env::temp_dir())?;
        std::fs::write(scratch.path.join("mask.go"), MASK_PROGRAM)?;
        // The helper needs nothing but the standard library: keep the
        // analyzed project's modules, flags and target platform, and
        // toolchain downloads, out of the build. `-trimpath` lets Go's
        // build cache hit although the scratch directory always differs.
        let mut child = Command::new(bin)
            .args(["run", "-trimpath", "mask.go"])
            .current_dir(&scratch.path)
            .env("GO111MODULE", "off")
            .env("GOTOOLCHAIN", "local")
            .env("GOFLAGS", "")
            .env_remove("GOOS")
            .env_remove("GOARCH")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|error| match error.kind() {
                ErrorKind::NotFound => MaskError::NotInstalled(bin.to_owned()),
                _ => MaskError::Io(error),
            })?;
        match (child.stdin.take(), child.stdout.take()) {
            (Some(stdin), Some(stdout)) => Ok(Self {
                stdin,
                stdout,
                scratch: Some(scratch),
            }),
            _ => Err(MaskError::Io(ErrorKind::BrokenPipe.into())),
        }
    }

    /// One round trip; `mask.go` documents the framing. The helper reads a
    /// whole request before it replies, so the pipes cannot deadlock.
    fn mask(&mut self, source: &str) -> Result<String, MaskError> {
        let size = u32::try_from(source.len())
            .map_err(|_| MaskError::Rejected("file exceeds 4 GiB".to_owned()))?;
        self.stdin.write_all(&size.to_le_bytes())?;
        self.stdin.write_all(source.as_bytes())?;

        let mut status = [0; 1];
        self.stdout.read_exact(&mut status)?;
        self.scratch = None;
        let mut size = [0; 4];
        self.stdout.read_exact(&mut size)?;
        let mut body = vec![0; u32::from_le_bytes(size) as usize];
        self.stdout.read_exact(&mut body)?;

        let body = String::from_utf8(body).map_err(|_| MaskError::Misaligned)?;
        if status != [0] {
            Err(MaskError::Rejected(body))
        } else if lines_up(source, &body) {
            Ok(body)
        } else {
            Err(MaskError::Misaligned)
        }
    }
}

/// A private directory for `mask.go`, removed on drop.
/// `tempfile` stays a dev-dependency: its `getrandom` would be a second
/// major version in the shipped binary.
struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    /// Claim the first free name under `base`; another thread, or a killed
    /// process with the same id, may hold the earlier ones.
    fn create_in(base: &Path) -> std::io::Result<Self> {
        for n in 0..1024 {
            let path = base.join(format!("agent-lens-go-{}-{n}", std::process::id()));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(ErrorKind::AlreadyExists.into())
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.path) {
            tracing::debug!(path = %self.path.display(), %error, "failed to remove go scratch dir");
        }
    }
}

/// Same length and the same line breaks, so every byte offset and row in
/// one text means the same place in the other.
fn lines_up(source: &str, masked: &str) -> bool {
    source.len() == masked.len()
        && source
            .bytes()
            .zip(masked.bytes())
            .all(|(a, b)| (a == b'\n') == (b == b'\n'))
}

/// Whether tests can use the real toolchain. CI images without Go skip
/// the live cases, as the Quint adapter's do.
#[cfg(test)]
pub(crate) fn go_is_installed() -> bool {
    Command::new("go").arg("version").output().is_ok()
}

/// Whether tests can expect `go/parser` to take methods with type
/// parameters, which it rejects before Go 1.27.
#[cfg(test)]
pub(crate) fn go_parses_generic_methods() -> bool {
    let Ok(output) = Command::new("go").args(["env", "GOVERSION"]).output() else {
        return false;
    };
    let version = String::from_utf8_lossy(&output.stdout);
    version
        .trim()
        .strip_prefix("go1.")
        .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|minor| minor.parse::<u32>().ok())
        .is_some_and(|minor| minor >= 27)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case::same("a\nb", "a\nb", true)]
    #[case::overwritten("a\nb", "x\ny", true)]
    #[case::shorter("a\nb", "a\n", false)]
    #[case::line_break_lost("a\nb", "a b", false)]
    #[case::line_break_gained("a b", "a\nb", false)]
    fn lines_up_needs_equal_length_and_line_breaks(
        #[case] source: &str,
        #[case] masked: &str,
        #[case] expected: bool,
    ) {
        assert_eq!(lines_up(source, masked), expected);
    }

    #[test]
    fn a_missing_toolchain_is_told_apart_from_a_rejected_file() {
        let error = Helper::start("agent-lens-no-such-go").err().unwrap();
        assert!(matches!(error, MaskError::NotInstalled(_)), "{error}");
    }

    /// `true` exits without answering, like a `go run` that fails to build.
    #[cfg(unix)]
    #[test]
    fn a_helper_that_does_not_answer_is_dropped() {
        let mut helper = Some(Helper::start("true").unwrap());
        assert_eq!(ask(&mut helper, "package p\n"), None);
        assert!(helper.is_none());
        assert_eq!(ask(&mut helper, "package p\n"), None);
    }

    /// `new(T)` must stay a type: only a `new` the grammar rejects may lose
    /// its special reading. A `//line` directive must not shift offsets.
    #[rstest]
    #[case::literal("var _ = new(3)", "var _ = neW(3)")]
    #[case::nested("var _ = new(f(new(-1)))", "var _ = neW(f(neW(-1)))")]
    #[case::composite("var _ = new([]int{1})", "var _ = neW([]int{1})")]
    #[case::field_chain("var _ = new(a.b.c)", "var _ = neW(a.b.c)")]
    #[case::element("var _ = new(xs[0])", "var _ = neW(xs[0])")]
    #[case::element_of_call("var _ = new(f()[k])", "var _ = neW(f()[k])")]
    #[case::deref_of_call("var _ = new(*f())", "var _ = neW(*f())")]
    #[case::line_directive("//line x.go:90\nvar _ = new(3)", "//line x.go:90\nvar _ = neW(3)")]
    #[case::type_name("var _ = new(T)", "var _ = new(T)")]
    #[case::qualified("var _ = new(pkg.T)", "var _ = new(pkg.T)")]
    #[case::pointer("var _ = new(*T)", "var _ = new(*T)")]
    #[case::parenthesized("var _ = new((T))", "var _ = new((T))")]
    #[case::slice("var _ = new([]int)", "var _ = new([]int)")]
    #[case::generic("var _ = new(G[T])", "var _ = new(G[T])")]
    #[case::generic_two("var _ = new(p.G[T, U])", "var _ = new(p.G[T, U])")]
    #[case::shadowed_make("var _ = make(n - 1)", "var _ = makE(n - 1)")]
    #[case::make("var _ = make([]int, n-1)", "var _ = make([]int, n-1)")]
    #[case::no_argument("var _ = new()", "var _ = new()")]
    #[case::other_callee("var _ = x.new(3)", "var _ = x.new(3)")]
    #[case::generic_function("func F[P any](p P) {}", "func F[P any](p P) {}")]
    fn masks_only_what_the_grammar_lacks(#[case] decl: &str, #[case] expected: &str) {
        if !go_is_installed() {
            return;
        }
        let source = format!("package p\n\n{decl}\n");
        assert_eq!(
            Helper::start("go").unwrap().mask(&source).unwrap(),
            format!("package p\n\n{expected}\n")
        );
    }

    #[test]
    fn blanks_the_type_parameters_of_a_method() {
        if !go_parses_generic_methods() {
            return;
        }
        let source = "package p\n\nfunc (t T) M[\n\tP any, // é\n](p P) {}\n";
        assert_eq!(
            Helper::start("go").unwrap().mask(source).unwrap(),
            "package p\n\nfunc (t T) M \n             \n (p P) {}\n"
        );
    }

    #[test]
    fn scratch_dirs_do_not_collide_and_are_removed_on_drop() {
        let base = tempfile::tempdir().unwrap();
        let first = ScratchDir::create_in(base.path()).unwrap();
        let second = ScratchDir::create_in(base.path()).unwrap();
        assert_ne!(first.path, second.path);
        drop((first, second));
        assert_eq!(std::fs::read_dir(base.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_missing_temp_dir_is_an_error() {
        let base = tempfile::tempdir().unwrap();
        let error = ScratchDir::create_in(&base.path().join("missing"))
            .err()
            .unwrap();
        assert_eq!(error.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn the_scratch_dir_is_gone_after_the_first_reply() {
        if !go_is_installed() {
            return;
        }
        let mut helper = Helper::start("go").unwrap();
        let path = helper.scratch.as_ref().unwrap().path.clone();
        assert!(path.exists());
        helper.mask("package p\n").unwrap();
        assert!(!path.exists());
        helper.mask("package q\n").unwrap();
    }

    #[test]
    fn one_helper_answers_again_after_rejecting_a_file() {
        if !go_is_installed() {
            return;
        }
        let mut helper = Some(Helper::start("go").unwrap());
        assert_eq!(ask(&mut helper, "package p\nfunc !!! {"), None);
        assert_eq!(ask(&mut helper, "package p\n"), None);
        assert_eq!(
            ask(&mut helper, "package p\nvar x = new(3)\n").as_deref(),
            Some("package p\nvar x = neW(3)\n")
        );
    }
}

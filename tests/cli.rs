//! End-to-end tests for the `strict-kwargs` command-line interface.
//!
//! These drive the *compiled* binary so argument parsing, subcommand
//! dispatch, exit codes and stdout/stderr behaviour are verified the way a
//! user experiences them, rather than by calling the library directly.

// `expect`/`unwrap` are idiomatic in tests; this is an integration-test crate
// (not `#[cfg(test)]`), so the repo's `allow-*-in-tests` does not apply here.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_strict-kwargs");
const CACHE_DIR_ENV_VAR: &str = "STRICT_KWARGS_CACHE_DIR";

struct Project {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Project {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let project = Self { _temp: temp, root };
        project.write(
            "pyproject.toml",
            "[project]\nname = \"t\"\nversion = \"0\"\n",
        )
    }

    fn write(self, rel: &str, contents: &str) -> Self {
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(path, contents).expect("write");
        self
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.root.join(rel)).expect("read")
    }

    fn path(&self, rel: &str) -> std::path::PathBuf {
        self.root.join(rel)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .current_dir(&self.root)
            .env_remove(CACHE_DIR_ENV_VAR)
            .output()
            .expect("spawn strict-kwargs")
    }

    fn run_from(args: &[&str], cwd: &Path) -> Output {
        Command::new(BIN)
            .args(args)
            .current_dir(cwd)
            .env_remove(CACHE_DIR_ENV_VAR)
            .output()
            .expect("spawn strict-kwargs")
    }

    fn run_with_cache_env(&self, args: &[&str], cache_dir: &Path) -> Output {
        Command::new(BIN)
            .args(args)
            .current_dir(&self.root)
            .env(CACHE_DIR_ENV_VAR, cache_dir)
            .output()
            .expect("spawn strict-kwargs")
    }

    /// Run a copy of the built binary with a controlled executable search path.
    ///
    /// The isolated directory and PATH ensure no external inference engine is
    /// available, regardless of executables installed on the test host.
    fn run_isolated(&self, args: &[&str], bin_subdir: &str, path_dir: &Path) -> Output {
        let bin_dir = self.root.join(bin_subdir);
        std::fs::create_dir_all(&bin_dir).expect("mkdir");
        let exe = bin_dir.join(if cfg!(windows) {
            "strict-kwargs.exe"
        } else {
            "strict-kwargs"
        });
        std::fs::copy(BIN, &exe).expect("copy strict-kwargs");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))
                .expect("chmod strict-kwargs copy");
        }
        // A freshly-copied executable can fail to exec with ETXTBSY ("Text
        // file busy", raw OS error 26): in this multithreaded test binary
        // another thread's `fork` may still hold a write fd to the copy when
        // we `exec` it. It is transient — retry a few times before failing.
        for _ in 0..19 {
            let result = Command::new(&exe)
                .args(args)
                .current_dir(&self.root)
                .env("PATH", path_dir)
                .env_remove(CACHE_DIR_ENV_VAR)
                .output();
            match result {
                Err(ref error) if error.raw_os_error() == Some(26) => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                other => return other.expect("spawn strict-kwargs"),
            }
        }
        Command::new(&exe)
            .args(args)
            .current_dir(&self.root)
            .env("PATH", path_dir)
            .env_remove(CACHE_DIR_ENV_VAR)
            .output()
            .expect("spawn strict-kwargs (after ETXTBSY retries)")
    }

    /// Check and fix using only the bundled inference engine.
    fn run_without_ty(&self, args: &[&str]) -> Output {
        let empty = self.root.join("__no_ty_path__");
        std::fs::create_dir_all(&empty).expect("mkdir");
        self.run_isolated(args, "__no_ty_bin__", &empty)
    }
}

fn code(output: &Output) -> i32 {
    output.status.code().expect("exit code")
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("utf8 stderr")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("utf8 stdout")
}

fn combined_output(output: &Output) -> String {
    format!("{}{}", stdout(output), stderr(output))
}

#[test]
fn check_clean_exits_zero() {
    let project = Project::new().write("main.py", "def f(a: int) -> None: ...\nf(a=1)\n");
    // Explicit path argument.
    let output = project.run(&["check", "main.py"]);
    assert_eq!(code(&output), 0, "stderr: {}", stderr(&output));
    assert_eq!(stderr(&output), "");
}

#[test]
fn check_default_path_dot_reports_violation() {
    let project = Project::new().write("main.py", "def f(a: int) -> None: ...\nf(1)\n");
    // No path argument => clap's default `.`; also exercises project-root
    // auto-discovery from the first path.
    let output = project.run(&["check"]);
    assert_eq!(code(&output), 1);
    let err = combined_output(&output);
    assert!(err.contains("Too many positional"), "stderr: {err}");
    assert!(err.contains("main.py"));
}

#[test]
fn check_ty_fallback_uses_project_root_when_caller_cwd_differs() {
    // Function-local imports are intentionally outside the built-in
    // resolver's module-scope import index, so this diagnostic depends on
    // `ty`. Running from another cwd must not make ty lose first-party
    // project imports.
    let project = Project::new()
        .write("svc.py", "def run(a: int) -> None: ...\n")
        .write(
            "app.py",
            "def driver() -> None:\n    import svc\n    svc.run(1)\n",
        );
    let outside = tempfile::tempdir().expect("tempdir");
    let app = project.root.join("app.py");
    let app = app.to_str().expect("utf8 path");
    let output = Project::run_from(&["check", app], outside.path());
    assert_eq!(code(&output), 1, "stderr: {}", stderr(&output));
    let out = combined_output(&output);
    assert!(out.contains("Too many positional"), "output: {out}");
    assert!(out.contains("\"run\""), "output: {out}");
}

#[test]
fn check_json_output_writes_structured_diagnostics_to_stdout() {
    let project = Project::new().write("main.py", "def f(a: int) -> None: ...\nf(1)\n");
    let output = project.run(&["check", "--output-format", "json", "main.py"]);
    assert_eq!(code(&output), 1);
    assert_eq!(stderr(&output), "");

    let json: serde_json::Value = serde_json::from_str(&stdout(&output)).expect("json output");
    let diagnostic = json.as_array().expect("diagnostic array")[0].clone();
    assert_eq!(diagnostic["code"], "KW001");
    assert_eq!(diagnostic["filename"], "main.py");
    assert_eq!(diagnostic["location"]["row"], 2);
    assert_eq!(diagnostic["location"]["column"], 1);
    assert_eq!(
        diagnostic["message"],
        "Too many positional arguments for \"f\" (got 1, maximum 0)"
    );
    assert_eq!(diagnostic["callee"], "\"f\"");
}

#[test]
fn error_on_unused_noqa_flag_reports_kw002_and_fails() {
    let project = Project::new().write(
        "main.py",
        "def f(a: int) -> None: ...\nf(a=1)  # noqa: KW001\n",
    );
    assert_eq!(code(&project.run(&["check", "main.py"])), 0);

    let output = project.run(&["check", "--error-on-unused-noqa", "main.py"]);
    assert_eq!(code(&output), 1, "stderr: {}", stderr(&output));
    let out = stdout(&output);
    assert!(
        out.contains("main.py:2:9: KW002 Unused `noqa` directive (unused: `KW001`)"),
        "stdout: {out}"
    );
    assert!(out.contains("Found 1 error."), "stdout: {out}");
}

#[test]
fn error_on_unused_noqa_can_be_enabled_by_config() {
    let project = Project::new()
        .write(
            "pyproject.toml",
            "[project]\nname = \"t\"\nversion = \"0\"\n\
             [tool.strict_kwargs]\nerror_on_unused_noqa = true\n",
        )
        .write(
            "main.py",
            "def f(a: int) -> None: ...\nf(a=1)  # noqa: KW001\n",
        );
    let output = project.run(&["check", "--output-format", "json", "main.py"]);
    assert_eq!(code(&output), 1, "stderr: {}", stderr(&output));

    let json: serde_json::Value = serde_json::from_str(&stdout(&output)).expect("json output");
    let diagnostic = json.as_array().expect("diagnostic array")[0].clone();
    assert_eq!(diagnostic["code"], "KW002");
    assert_eq!(diagnostic["location"]["row"], 2);
    assert_eq!(diagnostic["location"]["column"], 9);
    assert_eq!(
        diagnostic["message"],
        "Unused `noqa` directive (unused: `KW001`)"
    );
    // The rule names no callee, so the field is absent rather than empty.
    assert_eq!(diagnostic.get("callee"), None);
}

#[test]
fn error_on_unused_noqa_is_rejected_with_fix() {
    let project = Project::new().write(
        "main.py",
        "def f(a: int) -> None: ...\nf(a=1)  # noqa: KW001\n",
    );
    let output = project.run(&["check", "--fix", "--error-on-unused-noqa", "main.py"]);
    assert_eq!(code(&output), 2);
    let err = combined_output(&output);
    assert!(err.contains("--error-on-unused-noqa"), "stderr: {err}");
    // The file is left untouched by a rejected invocation.
    assert!(project.read("main.py").contains("# noqa: KW001"));
}

#[test]
fn unused_noqa_errors_survive_a_warm_cache_run() {
    let project = Project::new().write(
        "main.py",
        "def f(a: int) -> None: ...\nf(a=1)  # noqa: KW001\n",
    );
    let cache_dir = project.root.join("cache");
    let args = ["check", "--error-on-unused-noqa", "main.py"];
    let cold = project.run_with_cache_env(&args, &cache_dir);
    let warm = project.run_with_cache_env(&args, &cache_dir);
    assert_eq!(code(&cold), 1, "stderr: {}", stderr(&cold));
    assert_eq!(code(&warm), 1, "stderr: {}", stderr(&warm));
    assert_eq!(stdout(&warm), stdout(&cold));
    assert!(stdout(&warm).contains("KW002"), "stdout: {}", stdout(&warm));
}

#[test]
fn check_github_output_writes_annotations_to_stdout() {
    let project = Project::new().write("main.py", "def f(a: int) -> None: ...\nf(1)\n");
    let output = project.run(&["check", "--output-format", "github", "main.py"]);
    assert_eq!(code(&output), 1);
    assert_eq!(stderr(&output), "");
    assert_eq!(
        stdout(&output),
        "::error file=main.py,line=2,col=1,title=KW001::\
         Too many positional arguments for \"f\" (got 1, maximum 0)\n"
    );
}

#[test]
fn check_output_format_config_is_overridden_by_cli() {
    let project = Project::new()
        .write(
            "pyproject.toml",
            "[project]\nname = \"t\"\nversion = \"0\"\n\
             [tool.strict_kwargs]\noutput_format = \"json\"\n",
        )
        .write("main.py", "def f(a: int) -> None: ...\nf(1)\n");

    let configured = project.run(&["check", "main.py"]);
    assert_eq!(code(&configured), 1);
    assert_eq!(stderr(&configured), "");
    assert!(stdout(&configured).starts_with("[\n  {"));

    let overridden = project.run(&["check", "--output-format", "full", "main.py"]);
    assert_eq!(code(&overridden), 1);
    assert_eq!(stderr(&overridden), "");
    assert!(stdout(&overridden).contains("main.py:2:1: KW001"));
}

#[test]
fn check_explicit_project_root_flag() {
    let project = Project::new().write("pkg/m.py", "def f(a: int) -> None: ...\nf(1)\n");
    let root = project.root.to_string_lossy().into_owned();
    let output = project.run(&["check", "--project-root", &root, "pkg/m.py"]);
    assert_eq!(code(&output), 1);
    assert!(combined_output(&output).contains("Too many positional"));
}

#[test]
fn check_nonexistent_explicit_project_root_is_fatal_exit_two() {
    let project = Project::new().write("main.py", "def f(a: int) -> None: ...\nf(a=1)\n");
    let output = project.run(&["check", "--project-root", "does-not-exist", "main.py"]);
    let err = stderr(&output);
    assert_eq!(code(&output), 2, "stderr: {err}");
    assert_eq!(stdout(&output), "");
    assert!(err.contains("--project-root"), "stderr: {err}");
    assert!(err.contains("existing directory"), "stderr: {err}");
    assert!(err.contains("does-not-exist"), "stderr: {err}");
}

#[test]
fn check_file_explicit_project_root_is_fatal_exit_two() {
    let project = Project::new()
        .write("main.py", "def f(a: int) -> None: ...\nf(a=1)\n")
        .write("not-a-directory", "plain file\n");
    let output = project.run(&["check", "--project-root", "not-a-directory", "main.py"]);
    let err = stderr(&output);
    assert_eq!(code(&output), 2, "stderr: {err}");
    assert_eq!(stdout(&output), "");
    assert!(err.contains("--project-root"), "stderr: {err}");
    assert!(err.contains("existing directory"), "stderr: {err}");
    assert!(err.contains("not-a-directory"), "stderr: {err}");
}

#[test]
fn check_paths_from_multiple_projects_are_rejected_in_any_order() {
    let project = Project::new()
        .write(
            "a/pyproject.toml",
            "[tool.strict_kwargs]\nignore_names = [\"file.function\"]\n",
        )
        .write("b/pyproject.toml", "[project]\nname = \"b\"\n")
        .write(
            "a/file.py",
            "def function(value: int) -> None: ...\nfunction(1)\n",
        )
        .write(
            "b/file.py",
            "def function(value: int) -> None: ...\nfunction(1)\n",
        );

    for paths in [["a/file.py", "b/file.py"], ["b/file.py", "a/file.py"]] {
        let output = project.run(&["check", paths[0], paths[1]]);
        let err = stderr(&output);
        assert_eq!(code(&output), 2, "stderr: {err}");
        assert_eq!(stdout(&output), "");
        assert!(err.contains("multiple project roots"), "stderr: {err}");
        assert!(err.contains("separately"), "stderr: {err}");
    }
}

#[test]
fn check_required_version_mismatch_is_fatal_exit_two() {
    let project = Project::new()
        .write(
            "pyproject.toml",
            "[tool.strict_kwargs]\nrequired_version = \">=9999.0.0\"\n",
        )
        .write("main.py", "def f(a: int) -> None: ...\nf(a=1)\n");
    let output = project.run(&["check", "main.py"]);
    let err = combined_output(&output);
    assert_eq!(code(&output), 2, "stderr: {err}");
    assert!(err.contains("required_version"), "stderr: {err}");
    assert!(err.contains("not satisfied"), "stderr: {err}");
}

#[test]
fn check_bare_required_version_minimum_accepts_post_build() {
    let project = Project::new()
        .write(
            "pyproject.toml",
            "[tool.strict_kwargs]\nrequired_version = \">=2026.5.19\"\n",
        )
        .write("main.py", "def f(a: int) -> None: ...\nf(a=1)\n");
    let output = project.run(&["check", "main.py"]);
    assert_eq!(code(&output), 0, "stderr: {}", stderr(&output));
    assert_eq!(stderr(&output), "");
}

#[test]
fn check_unparsable_file_is_fatal_exit_two() {
    let project = Project::new().write("broken.py", "def f(:\n");
    let output = project.run(&["check", "broken.py"]);
    assert_eq!(code(&output), 2);
    assert!(
        stderr(&output).starts_with("error: "),
        "stderr: {}",
        stderr(&output)
    );
}

#[test]
fn check_directory_skips_parse_incompatible_file_with_warning() {
    let project = Project::new()
        .write("pkg/ok.py", "def f(a: int) -> None: ...\nf(1)\n")
        .write(
            "pkg/future_syntax.py",
            "match x:\n    case +1:\n        pass\n",
        );
    let output = project.run(&["check", "pkg"]);
    let err = combined_output(&output);
    assert_eq!(code(&output), 1, "stderr: {err}");
    assert!(err.contains("Too many positional"), "stderr: {err}");
    assert!(err.contains("ok.py"), "stderr: {err}");
    assert!(err.contains("warning: skipping"), "stderr: {err}");
    assert!(err.contains("future_syntax.py"), "stderr: {err}");
    assert!(err.contains("could not parse"), "stderr: {err}");
}

#[test]
fn check_explicit_parse_incompatible_file_is_fatal() {
    let project =
        Project::new().write("future_syntax.py", "match x:\n    case +1:\n        pass\n");
    let output = project.run(&["check", "future_syntax.py"]);
    let err = combined_output(&output);
    assert_eq!(code(&output), 2, "stderr: {err}");
    assert!(err.starts_with("error: "), "stderr: {err}");
    assert!(err.contains("Unary '+'"), "stderr: {err}");
}

/// `f(f(f(…f(1)…)))` nested `depth` deep, plus the `f` it calls.
fn deeply_nested_source(depth: usize) -> String {
    format!(
        "def f(a):\n    return a\n\n{}1{}\n",
        "f(".repeat(depth),
        ")".repeat(depth)
    )
}

#[test]
fn check_deeply_nested_file_fails_gracefully_not_with_sigabrt() {
    // Issue #54: this used to overflow the stack and abort the process with
    // SIGABRT (exit 134), taking a whole directory/pre-commit run down.
    //
    // Issue #83: the original guard only moved the cliff: depths around 3000
    // were graceful, while the reported 6000/10000-depth inputs still aborted.
    // Pin those exact repro depths.
    for depth in [6000, 10000] {
        let project = Project::new().write("deep.py", &deeply_nested_source(depth));
        let output = project.run(&["check", "deep.py"]);
        assert_eq!(code(&output), 2, "stderr: {}", stderr(&output));
        let err = combined_output(&output);
        assert!(err.contains("nesting too deep"), "stderr: {err}");
        assert!(err.contains(&depth.to_string()), "stderr: {err}");
    }
}

#[test]
fn fix_deeply_nested_file_fails_gracefully_not_with_sigabrt() {
    let project = Project::new().write("deep.py", &deeply_nested_source(6000));
    let output = project.run(&["check", "--fix", "deep.py"]);
    assert_eq!(code(&output), 2, "stderr: {}", stderr(&output));
    assert!(stderr(&output).contains("nesting too deep"));
}

/// Issue #83: a deeply-nested *dependency* (a module imported by a checked
/// file, lazily resolved via the index) must also be skipped gracefully.
/// Before the fix, lazy stub resolution called unguarded `parse_module` which
/// could crash the analysis thread on a too-deep module; now it goes through
/// `parse_module_guarded` so the stub is silently skipped (fail-closed).
#[test]
fn deeply_nested_dependency_is_skipped_not_sigabrt() {
    // `caller.py` imports from `deep_dep.py` (depth 6000 > MAX_NESTING_DEPTH).
    // The checker must not crash when lazily resolving the deep dependency.
    let project = Project::new()
        .write("deep_dep.py", &deeply_nested_source(6000))
        .write("caller.py", "import deep_dep\ndeep_dep.f(1)\n");
    let output = project.run(&["check", "caller.py"]);
    // Any graceful exit (0, 1, or 2) is acceptable; exit 134 (SIGABRT) is not.
    assert_ne!(
        code(&output),
        134,
        "crashed with SIGABRT; stderr: {}",
        stderr(&output)
    );
}

#[test]
fn check_nesting_at_the_limit_is_handled_on_the_large_stack() {
    // Exactly at the bound: accepted and analysed. This depth would overflow
    // the default thread stack on many platforms/build profiles; it succeeds
    // only because the analysis runs on the large dedicated stack, so this
    // pins that the bound is *deterministic* rather than crash-on-some-hosts.
    let project = Project::new().write("deep.py", &deeply_nested_source(1000));
    let output = project.run(&["check", "deep.py"]);
    assert_eq!(code(&output), 1, "stderr: {}", stderr(&output));
    assert!(combined_output(&output).contains("deep.py"));
}

/// Issue #53 part 1: one non-UTF-8 file must not abort the whole run (exit 2)
/// nor mask genuine violations in every other file. It is skipped with a
/// warning; the sibling's real violation is still reported.
#[test]
fn non_utf8_file_is_skipped_with_warning_and_does_not_mask_others() {
    let project = Project::new();
    std::fs::create_dir_all(project.root.join("pkg")).expect("mkdir");
    std::fs::write(
        project.root.join("pkg/ok.py"),
        "def f(a: int, b: int) -> None: ...\nf(1, 2)\n",
    )
    .expect("write ok.py");
    // One stray non-UTF-8 byte, no PEP 263 declaration.
    std::fs::write(project.root.join("pkg/legacy.py"), b"x = \"\xe9\"\n").expect("write legacy.py");

    let output = project.run(&["check", "pkg"]);
    let err = combined_output(&output);
    // Exit 1 (a real violation), not 2 (aborted).
    assert_eq!(code(&output), 1, "stderr: {err}");
    // ok.py's violation is still reported despite the stray sibling.
    assert!(err.contains("Too many positional"), "stderr: {err}");
    assert!(err.contains("ok.py"), "stderr: {err}");
    // legacy.py is reported as a skipped-file warning, not a fatal error.
    assert!(err.contains("warning: skipping"), "stderr: {err}");
    assert!(err.contains("legacy.py"), "stderr: {err}");
    assert!(
        !err.contains("stream did not contain valid UTF-8"),
        "stderr: {err}"
    );
}

/// Issue #82: a non-UTF-8 file with no PEP 263 declaration must not abort a
/// directory run or mask violations in sibling files even when the sibling's
/// function has no type annotations (built-in-resolver-only path) and
/// `--project-root` is passed explicitly.
#[test]
fn issue_82_undecodable_file_does_not_abort_directory_run() {
    let project = Project::new();
    std::fs::create_dir_all(project.root.join("dir")).expect("mkdir");
    std::fs::write(
        project.root.join("dir/ok.py"),
        "def f(a, b): return a\nf(1, 2)\n",
    )
    .expect("write ok.py");
    // Raw non-UTF-8 byte, no PEP 263 declaration — the exact case from #82.
    std::fs::write(project.root.join("dir/legacy.py"), b"x = \"\xe9\"\n").expect("write legacy.py");

    let output = project.run(&["check", "--project-root", ".", "dir"]);
    let err = combined_output(&output);
    // Exit 1 (a real violation), not 2 (aborted).
    assert_eq!(code(&output), 1, "stderr: {err}");
    // ok.py:2's violation is still reported despite the stray sibling.
    assert!(err.contains("ok.py"), "stderr: {err}");
    // legacy.py is reported as a skipped-file warning, not a fatal error.
    assert!(err.contains("warning: skipping"), "stderr: {err}");
    assert!(err.contains("legacy.py"), "stderr: {err}");
    assert!(
        !err.contains("stream did not contain valid UTF-8"),
        "stderr: {err}"
    );
}

/// A run whose *only* input is undecodable is a warning, not a failure: the
/// run proceeds, finds nothing, and exits 0 (issue #53).
#[test]
fn lone_non_utf8_file_warns_and_exits_zero() {
    let project = Project::new();
    std::fs::write(project.root.join("bin.py"), b"\x00\x01\xfe\xff").expect("write");
    let output = project.run(&["check", "bin.py"]);
    assert_eq!(code(&output), 0, "stderr: {}", stderr(&output));
    assert!(stderr(&output).contains("warning: skipping"));
}

/// Issue #53 part 2: a PEP 263 `coding:` declaration is honored, so a
/// legacy-encoded but valid file is checked (and its violation reported)
/// rather than rejected as an internal error.
#[test]
fn pep263_latin1_declaration_is_honored() {
    let project = Project::new();
    // `# -*- coding: latin-1 -*-`, a lone latin-1 (0xE9) byte in a comment,
    // then a genuine violation. Without PEP 263 this is invalid UTF-8 (exit 2).
    std::fs::write(
        project.root.join("legacy.py"),
        b"# -*- coding: latin-1 -*-\n# byte: \xe9\ndef f(a: int, b: int) -> None: ...\nf(1, 2)\n",
    )
    .expect("write");
    let output = project.run(&["check", "legacy.py"]);
    let err = combined_output(&output);
    assert_eq!(code(&output), 1, "stderr: {err}");
    assert!(err.contains("Too many positional"), "stderr: {err}");
    assert!(!err.contains("valid UTF-8"), "stderr: {err}");
    assert!(!err.contains("warning: skipping"), "stderr: {err}");
}

/// Issue #251: in-place fixes must emit the original PEP 263 codec rather
/// than writing the decoded Rust string as UTF-8 under a latin-1 declaration.
#[test]
fn fix_preserves_pep263_latin1_bytes() {
    let project = Project::new();
    let path = project.root.join("legacy.py");
    std::fs::write(
        &path,
        b"# coding: latin-1\ntext = \"\xe9\"\ndef f(a: int) -> None: ...\nf(1)\n",
    )
    .expect("write legacy.py");

    let output = project.run(&["check", "--fix", "legacy.py"]);
    assert_eq!(code(&output), 0, "stderr: {}", stderr(&output));
    assert_eq!(
        std::fs::read(path).expect("read legacy.py"),
        b"# coding: latin-1\ntext = \"\xe9\"\ndef f(a: int) -> None: ...\nf(a=1)\n"
    );
}

/// `fix` is robust to the same stray file: the undecodable one is skipped
/// with a warning while the fixable sibling is still rewritten (issue #53).
#[test]
fn fix_skips_non_utf8_file_and_still_fixes_others() {
    let project = Project::new();
    std::fs::create_dir_all(project.root.join("pkg")).expect("mkdir");
    std::fs::write(
        project.root.join("pkg/ok.py"),
        "def f(a: int, b: int) -> None: ...\nf(1, 2)\n",
    )
    .expect("write ok.py");
    std::fs::write(project.root.join("pkg/legacy.py"), b"x = \"\xe9\"\n").expect("write legacy.py");

    let output = project.run(&["check", "--fix", "pkg"]);
    let err = combined_output(&output);
    assert_eq!(code(&output), 0, "stderr: {err}");
    assert!(err.contains("warning: skipping"), "stderr: {err}");
    assert!(err.contains("legacy.py"), "stderr: {err}");
    // The fixable sibling was still rewritten.
    assert_eq!(
        project.read("pkg/ok.py"),
        "def f(a: int, b: int) -> None: ...\nf(a=1, b=2)\n"
    );
    // The stray file is left exactly as it was (untouched bytes).
    assert_eq!(
        std::fs::read(project.root.join("pkg/legacy.py")).expect("read"),
        b"x = \"\xe9\"\n"
    );
}

#[cfg(unix)]
#[test]
fn fix_does_not_follow_a_nested_directory_symlink_outside_the_requested_tree() {
    use std::os::unix::fs::symlink;

    let project = Project::new();
    let outside = tempfile::tempdir().expect("outside tempdir");
    let external = outside.path().join("external.py");
    std::fs::write(&external, "def f(*, x): pass\nf(1)\n").expect("write external source");
    symlink(outside.path(), project.root.join("vendor-link")).expect("create directory symlink");

    let output = project.run(&["check", "--fix", "."]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        std::fs::read_to_string(external).expect("read external source"),
        "def f(*, x): pass\nf(1)\n"
    );
}

#[test]
fn fix_scoped_to_subdirectory_skips_files_outside_scope() {
    let project = Project::new()
        .write("pkg/ok.py", "def f(a: int) -> None: ...\nf(1)\n")
        .write("other.py", "def g(a: int) -> None: ...\ng(1)\n");
    let output = project.run(&["check", "--fix", "pkg"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        project.read("pkg/ok.py"),
        "def f(a: int) -> None: ...\nf(a=1)\n"
    );
    assert_eq!(
        project.read("other.py"),
        "def g(a: int) -> None: ...\ng(1)\n"
    );
}

#[test]
fn fix_explicit_file_does_not_touch_other_files() {
    let project = Project::new()
        .write("main.py", "def f(a: int) -> None: ...\nf(1)\n")
        .write("other.py", "def g(a: int) -> None: ...\ng(1)\n");
    let output = project.run(&["check", "--fix", "main.py"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        project.read("main.py"),
        "def f(a: int) -> None: ...\nf(a=1)\n"
    );
    assert_eq!(
        project.read("other.py"),
        "def g(a: int) -> None: ...\ng(1)\n"
    );
}

#[cfg(unix)]
#[test]
fn fix_subdirectory_does_not_follow_symlink_outside_scope() {
    use std::os::unix::fs::symlink;

    let project = Project::new().write("pkg/ok.py", "def f(a: int) -> None: ...\nf(1)\n");
    let outside = tempfile::tempdir().expect("outside tempdir");
    let escape = outside.path().join("escape.py");
    std::fs::write(&escape, "def f(a: int) -> None: ...\nf(1)\n").expect("write escape source");
    symlink(outside.path(), project.root.join("pkg/link")).expect("create directory symlink");

    let output = project.run(&["check", "--fix", "pkg"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        project.read("pkg/ok.py"),
        "def f(a: int) -> None: ...\nf(a=1)\n"
    );
    assert_eq!(
        std::fs::read_to_string(&escape).expect("read escape source"),
        "def f(a: int) -> None: ...\nf(1)\n"
    );
}

#[test]
fn fix_directory_skips_parse_incompatible_file_and_still_fixes_others() {
    let project = Project::new()
        .write("pkg/ok.py", "def f(a: int) -> None: ...\nf(1)\n")
        .write(
            "pkg/future_syntax.py",
            "match x:\n    case +1:\n        pass\n",
        );

    let output = project.run(&["check", "--fix", "pkg"]);
    let err = combined_output(&output);
    assert_eq!(code(&output), 0, "stderr: {err}");
    assert!(err.contains("warning: skipping"), "stderr: {err}");
    assert!(err.contains("future_syntax.py"), "stderr: {err}");
    assert_eq!(
        project.read("pkg/ok.py"),
        "def f(a: int) -> None: ...\nf(a=1)\n"
    );
}

#[test]
fn check_nonexistent_path_is_fatal_exit_two() {
    // A mistyped target must not report "clean" (exit 0) in CI; like ruff,
    // it is a hard error (issue #55).
    let project = Project::new();
    let output = project.run(&["check", "typo_does_not_exist.py"]);
    assert_eq!(code(&output), 2, "stderr: {}", stderr(&output));
    let err = combined_output(&output);
    assert!(err.starts_with("error: "), "stderr: {err}");
    assert!(err.contains("no such file or directory"), "stderr: {err}");
    assert!(err.contains("typo_does_not_exist.py"), "stderr: {err}");
}

#[test]
fn check_nonexistent_dir_is_fatal_exit_two() {
    // A mistyped directory target must not report "clean" (exit 0); like a
    // mistyped file it is a hard error (issue #84).
    let project = Project::new();
    let output = project.run(&["check", "no_such_dir/"]);
    assert_eq!(code(&output), 2, "stderr: {}", stderr(&output));
    let err = combined_output(&output);
    assert!(err.starts_with("error: "), "stderr: {err}");
    assert!(err.contains("no such file or directory"), "stderr: {err}");
    assert!(err.contains("no_such_dir"), "stderr: {err}");
}

/// Issue #252: failing to traverse a requested directory is an operational
/// error, not permission to report an incomplete scan as clean.
#[cfg(unix)]
#[test]
fn check_unreadable_directory_is_fatal_exit_two() {
    use std::os::unix::fs::PermissionsExt;

    let project = Project::new().write("locked/main.py", "def f(a: int) -> None: ...\nf(1)\n");
    let locked = project.root.join("locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
        .expect("lock directory");

    let output = project.run(&["check", "."]);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700))
        .expect("restore directory");

    assert_eq!(code(&output), 2, "stderr: {}", stderr(&output));
    let err = stderr(&output);
    assert!(err.starts_with("error: "), "stderr: {err}");
    assert!(err.contains("locked"), "stderr: {err}");
}

#[test]
fn fix_nonexistent_path_is_fatal_exit_two() {
    // A mistyped target passed to `fix` must not exit 0 silently (issue #84).
    let project = Project::new();
    let output = project.run(&["check", "--fix", "typo_does_not_exist.py"]);
    assert_eq!(code(&output), 2, "stderr: {}", stderr(&output));
    let err = combined_output(&output);
    assert!(err.starts_with("error: "), "stderr: {err}");
    assert!(err.contains("no such file or directory"), "stderr: {err}");
    assert!(err.contains("typo_does_not_exist.py"), "stderr: {err}");
}

#[test]
fn fix_nonexistent_dir_is_fatal_exit_two() {
    // A mistyped directory target passed to `fix` must not exit 0 silently
    // (issue #84).
    let project = Project::new();
    let output = project.run(&["check", "--fix", "no_such_dir/"]);
    assert_eq!(code(&output), 2, "stderr: {}", stderr(&output));
    let err = combined_output(&output);
    assert!(err.starts_with("error: "), "stderr: {err}");
    assert!(err.contains("no such file or directory"), "stderr: {err}");
    assert!(err.contains("no_such_dir"), "stderr: {err}");
}

#[test]
fn check_invalid_config_is_fatal_exit_two() {
    // `ignore_names` is a string, not a list: running with defaults would
    // silently not apply the user's config. Reported as a hard error
    // instead (issue #55).
    let project = Project::new()
        .write(
            "pyproject.toml",
            "[tool.strict_kwargs]\nignore_names = \"not-a-list\"\n",
        )
        .write("main.py", "def f(a: int) -> None: ...\nf(a=1)\n");
    let output = project.run(&["check", "main.py"]);
    assert_eq!(code(&output), 2, "stderr: {}", stderr(&output));
    let err = combined_output(&output);
    assert!(err.starts_with("error: "), "stderr: {err}");
    assert!(err.contains("pyproject.toml"), "stderr: {err}");
    assert!(
        err.contains("invalid `[tool.strict_kwargs]` table"),
        "stderr: {err}"
    );
}

#[test]
fn check_unknown_config_key_is_fatal_exit_two() {
    let project = Project::new()
        .write(
            "pyproject.toml",
            "[tool.strict_kwargs]\nignore_nams = [\"main.f\"]\n",
        )
        .write("main.py", "def f(value): ...\nf(1)\n");
    let output = project.run(&["check", "main.py"]);
    assert_eq!(code(&output), 2, "stderr: {}", stderr(&output));
    let err = combined_output(&output);
    assert!(err.starts_with("error: "), "stderr: {err}");
    assert!(err.contains("pyproject.toml"), "stderr: {err}");
    assert!(
        err.contains(&["ignore_", "na", "ms"].concat()),
        "stderr: {err}"
    );
}

#[test]
fn check_uses_cache_dir_from_pyproject_relative_to_project_root() {
    let project = Project::new()
        .write(
            "pyproject.toml",
            "[tool.strict_kwargs]\ncache_dir = \".strict-kwargs-cache\"\n",
        )
        .write("main.py", "def f(a: int) -> None: ...\nf(a=1)\n");
    let output = project.run(&["check", "main.py"]);
    assert_eq!(code(&output), 0, "stderr: {}", stderr(&output));
    assert!(
        project.root.join(".strict-kwargs-cache").is_dir(),
        "configured cache dir should be created under the project root"
    );
}

#[test]
fn check_uses_absolute_cache_dir_from_pyproject_as_is() {
    let project = Project::new();
    let cache_dir = project.root.join("absolute-cache");
    let cache_dir_toml = cache_dir
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let pyproject = format!("[tool.strict_kwargs]\ncache_dir = \"{cache_dir_toml}\"\n");
    let project = project
        .write("pyproject.toml", &pyproject)
        .write("main.py", "def f(a: int) -> None: ...\nf(a=1)\n");
    let output = project.run(&["check", "main.py"]);
    assert_eq!(code(&output), 0, "stderr: {}", stderr(&output));
    assert!(
        cache_dir.is_dir(),
        "absolute configured cache dir should be used without project-root joining"
    );
}

#[test]
fn check_uses_cache_dir_from_environment() {
    let project = Project::new().write("main.py", "def f(a: int) -> None: ...\nf(a=1)\n");
    let cache_dir = project.root.join("env-cache");
    let output = project.run_with_cache_env(&["check", "main.py"], &cache_dir);
    assert_eq!(code(&output), 0, "stderr: {}", stderr(&output));
    assert!(
        cache_dir.is_dir(),
        "environment cache dir should be created"
    );
}

#[test]
fn check_ignores_empty_cache_dir_environment_variable() {
    let project = Project::new().write("main.py", "def f(a: int) -> None: ...\nf(a=1)\n");
    let output = Command::new(BIN)
        .args(["check", "main.py"])
        .current_dir(&project.root)
        .env(CACHE_DIR_ENV_VAR, "")
        .output()
        .expect("spawn strict-kwargs");
    assert_eq!(code(&output), 0, "stderr: {}", stderr(&output));
    assert!(
        !project.root.join("diagnostics.json").exists(),
        "empty STRICT_KWARGS_CACHE_DIR must not write cache into the project"
    );
}

#[test]
fn check_cache_dir_cli_overrides_config_and_environment() {
    let project = Project::new()
        .write(
            "pyproject.toml",
            "[tool.strict_kwargs]\ncache_dir = \"bad\"\n",
        )
        .write("main.py", "def f(a: int) -> None: ...\nf(a=1)\n");
    std::fs::write(project.root.join("bad"), b"not a directory").expect("write blocking file");
    let env_cache = project.root.join("env-cache");
    let output = project.run_with_cache_env(
        &["check", "--cache-dir", "cli-cache", "main.py"],
        &env_cache,
    );
    assert_eq!(code(&output), 0, "stderr: {}", stderr(&output));
    assert!(project.root.join("cli-cache").is_dir());
    assert!(!env_cache.exists(), "CLI cache dir should take precedence");
}

#[test]
fn check_cache_dir_config_overrides_environment() {
    let project = Project::new()
        .write(
            "pyproject.toml",
            "[tool.strict_kwargs]\ncache_dir = \"bad\"\n",
        )
        .write("main.py", "def f(a: int) -> None: ...\nf(a=1)\n");
    std::fs::write(project.root.join("bad"), b"not a directory").expect("write blocking file");
    let env_cache = project.root.join("env-cache");
    let output = project.run_with_cache_env(&["check", "main.py"], &env_cache);
    assert_eq!(code(&output), 2, "stderr: {}", stderr(&output));
    let err = combined_output(&output);
    assert!(err.starts_with("error: "), "stderr: {err}");
    assert!(
        !env_cache.exists(),
        "config cache dir should take precedence"
    );
}

#[test]
fn fix_invalid_config_is_fatal_exit_two() {
    // Same config validation as `check`: `fix` must not silently run with
    // defaults when the user supplied an invalid table.
    let project = Project::new()
        .write(
            "pyproject.toml",
            "[tool.strict_kwargs]\nignore_names = \"not-a-list\"\n",
        )
        .write("main.py", "def f(a: int) -> None: ...\nf(a=1)\n");
    let output = project.run(&["check", "--fix", "main.py"]);
    assert_eq!(code(&output), 2, "stderr: {}", stderr(&output));
    let err = combined_output(&output);
    assert!(err.starts_with("error: "), "stderr: {err}");
    assert!(err.contains("pyproject.toml"), "stderr: {err}");
    assert!(
        err.contains("invalid `[tool.strict_kwargs]` table"),
        "stderr: {err}"
    );
}

#[test]
fn check_invalid_python_warns_but_continues() {
    // A nonexistent `--python` no longer silently disables the explicit
    // environment: it is reported, then the run falls back to ty's own
    // discovery (issue #55). The file is clean, so the run still exits 0.
    let project = Project::new().write("main.py", "def f(a: int) -> None: ...\nf(a=1)\n");
    let output = project.run(&["check", "--python", "/no/such/python", "main.py"]);
    assert_eq!(code(&output), 0, "stderr: {}", stderr(&output));
    let err = combined_output(&output);
    assert!(
        err.contains("--python /no/such/python does not exist"),
        "stderr: {err}"
    );
    assert!(
        err.contains("ty's own environment discovery"),
        "stderr: {err}"
    );
}

#[test]
fn check_existing_non_python_path_is_fatal_exit_two() {
    let project = Project::new()
        .write("main.py", "def f(a: int) -> None: ...\nf(a=1)\n")
        .write("README.md", "not Python\n");
    let output = project.run(&["check", "--python", "README.md", "main.py"]);
    let err = stderr(&output);
    assert_eq!(code(&output), 2, "stderr: {err}");
    assert_eq!(stdout(&output), "");
    assert!(err.contains("--python"), "stderr: {err}");
    assert!(err.contains("Python interpreter"), "stderr: {err}");
    assert!(err.contains("README.md"), "stderr: {err}");
}

#[test]
fn fix_reports_when_nothing_to_fix() {
    let project = Project::new().write("main.py", "def f(a: int) -> None: ...\nf(a=1)\n");
    let output = project.run(&["check", "--fix", "main.py"]);
    assert_eq!(code(&output), 0);
    assert_eq!(stderr(&output), "");
    assert_eq!(stdout(&output), "All checks passed!\n");
}

#[test]
fn fix_and_diff_are_mutually_exclusive() {
    let source = "def f(a: int) -> None: ...\nf(1)\n";
    let project = Project::new().write("main.py", source);
    let output = project.run(&["check", "--fix", "--diff", "main.py"]);
    assert_eq!(code(&output), 2, "stderr: {}", stderr(&output));
    let err = stderr(&output);
    assert!(err.contains("--fix"), "stderr: {err}");
    assert!(err.contains("--diff"), "stderr: {err}");
    assert_eq!(project.read("main.py"), source);
}

#[test]
fn unsafe_fixes_requires_fix_or_diff() {
    let project = Project::new().write("main.py", "def f(value): ...\nf(1)\n");
    let output = project.run(&["check", "--unsafe-fixes", "main.py"]);
    assert_eq!(code(&output), 2, "stderr: {}", stderr(&output));
    let err = stderr(&output);
    assert!(err.contains("--unsafe-fixes"), "stderr: {err}");
    assert!(
        err.contains("--fix") && err.contains("--diff"),
        "stderr: {err}"
    );
}

#[test]
fn fix_rejects_output_format() {
    let project = Project::new().write("main.py", "def f(value): ...\nf(1)\n");
    let output = project.run(&["check", "--fix", "--output-format", "json", "main.py"]);
    assert_eq!(code(&output), 2, "stderr: {}", stderr(&output));
    let err = stderr(&output);
    assert!(err.contains("--fix"), "stderr: {err}");
    assert!(err.contains("--output-format"), "stderr: {err}");
}

#[test]
fn diff_rejects_output_format() {
    let project = Project::new().write("main.py", "def f(value): ...\nf(1)\n");
    let output = project.run(&["check", "--diff", "--output-format", "github", "main.py"]);
    assert_eq!(code(&output), 2, "stderr: {}", stderr(&output));
    let err = stderr(&output);
    assert!(err.contains("--diff"), "stderr: {err}");
    assert!(err.contains("--output-format"), "stderr: {err}");
}

#[test]
fn fix_modes_reject_cache_dir() {
    let project = Project::new().write("main.py", "def f(value): ...\nf(1)\n");
    for mode in ["--fix", "--diff"] {
        let output = project.run(&["check", mode, "--cache-dir", "cache", "main.py"]);
        assert_eq!(code(&output), 2, "stderr: {}", stderr(&output));
        let err = stderr(&output);
        assert!(err.contains(mode), "stderr: {err}");
        assert!(err.contains("--cache-dir"), "stderr: {err}");
    }
    assert!(!project.root.join("cache").exists());
}

#[test]
fn fix_diff_prints_patch_without_writing() {
    let source = "def f(a: int) -> None: ...\nf(1)\n";
    let project = Project::new().write("main.py", source);
    let output = project.run(&["check", "--diff", "main.py"]);
    assert_eq!(code(&output), 0);
    let patch = stdout(&output);
    assert!(patch.contains("--- a/"), "patch: {patch}");
    assert!(patch.contains("-f(1)"));
    assert!(patch.contains("+f(a=1)"));
    assert!(
        stderr(&output).contains("Would fix 1 error."),
        "stderr: {}",
        stderr(&output)
    );
    // `--diff` must not modify the file.
    assert_eq!(project.read("main.py"), source);
}

/// `--diff` never writes the planned fixes, so it must not resolve a fix
/// journal either: the rollback would be the only change it made to the working
/// tree. `--fix` still resolves it (issues #1117, #1279).
#[test]
fn fix_diff_leaves_a_pending_fix_journal_alone() {
    let fixed = "FIXED_MARKER = 2\n";
    let project = Project::new()
        .write("a.py", fixed)
        .write("b.py", "def f(value: int) -> None: ...\nf(1)\n")
        .write(".strict-kwargs-fix-999-0.old", "ORIGINAL_MARKER = 1\n");
    let digest = fnv1a(fixed.as_bytes());
    let journal = serde_json::json!({
        "committed": false,
        "entries": [{
            "destination": project.path("a.py"),
            "staged": project.path(".strict-kwargs-fix-999-0.new"),
            "backup": project.path(".strict-kwargs-fix-999-0.old"),
            "fixed_digest": digest,
        }],
    });
    let project = project.write(
        ".strict-kwargs-fix-journal-999.json",
        &serde_json::to_string(&journal).expect("serialize journal"),
    );

    let output = project.run(&["check", "--diff", "."]);
    assert_eq!(code(&output), 0, "stderr: {}", stderr(&output));
    assert_eq!(
        project.read("a.py"),
        fixed,
        "--diff must not roll the journal back"
    );

    let output = project.run(&["check", "--fix", "."]);
    assert_eq!(code(&output), 0, "stderr: {}", stderr(&output));
    assert_eq!(
        project.read("a.py"),
        "ORIGINAL_MARKER = 1\n",
        "--fix still resolves the journal"
    );
}

/// FNV-1a over a length prefix then the bytes, matching `fix::content_digest`.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut state: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |byte: u8| {
        state ^= u64::from(byte);
        state = state.wrapping_mul(0x0000_0100_0000_01b3);
    };
    for byte in (bytes.len() as u64).to_le_bytes() {
        mix(byte);
    }
    for &byte in bytes {
        mix(byte);
    }
    state
}

#[test]
fn fix_diff_marks_missing_final_newline() {
    let project = Project::new();
    std::fs::write(
        project.root.join("main.py"),
        b"def f(a: int) -> None: ...\nf(1)",
    )
    .expect("write source without trailing newline");
    let output = project.run(&["check", "--diff", "main.py"]);
    assert_eq!(code(&output), 0);
    let patch = stdout(&output);
    assert!(
        patch.contains("\\ No newline at end of file"),
        "patch: {patch}"
    );
}

#[test]
fn fix_diff_marks_missing_newline_on_unchanged_context_line() {
    let project = Project::new();
    std::fs::write(
        project.root.join("main.py"),
        b"def f(a: int) -> None: ...\nf(1)\n# unchanged",
    )
    .expect("write source without trailing newline");
    let output = project.run(&["check", "--diff", "main.py"]);
    assert_eq!(code(&output), 0);
    let patch = stdout(&output);
    assert!(
        patch.contains(" # unchanged\n\\ No newline at end of file\n"),
        "patch: {patch}"
    );
}

#[test]
fn fix_diff_uses_project_relative_headers_for_absolute_input() {
    let project = Project::new().write("main.py", "def f(a: int) -> None: ...\nf(1)\n");
    let absolute = project.root.join("main.py").to_string_lossy().into_owned();
    let output = project.run(&["check", "--diff", &absolute]);
    let patch = stdout(&output);
    assert!(patch.contains("--- a/main.py"), "patch: {patch}");
    assert!(patch.contains("+++ b/main.py"), "patch: {patch}");
    assert!(!patch.contains("a//"), "patch: {patch}");
}

#[test]
fn fix_diff_handles_closed_stdout_without_panicking() {
    let mut source = String::from("def f(value: int) -> None: ...\n");
    for _ in 0..5_000 {
        source.push_str("f(1)\n");
    }
    let project = Project::new().write("main.py", &source);
    let mut child = Command::new(BIN)
        .args(["check", "--diff", "main.py"])
        .current_dir(&project.root)
        .env_remove(CACHE_DIR_ENV_VAR)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn strict-kwargs");
    drop(child.stdout.take());
    let output = child.wait_with_output().expect("wait for strict-kwargs");
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(!err.contains("panicked"), "stderr: {err}");
    assert!(!err.contains("backtrace"), "stderr: {err}");
}

#[test]
fn fix_diff_plural_summary() {
    let project = Project::new()
        .write(
            "a.py",
            "def f(a: int, b: int) -> None: ...\nf(1, 2)\nf(3, 4)\n",
        )
        .write("b.py", "def g(a: int) -> None: ...\ng(9)\n");
    let output = project.run(&["check", "--diff", "a.py", "b.py"]);
    assert_eq!(code(&output), 0);
    let err = combined_output(&output);
    assert!(err.contains("Would fix 3 errors."), "stderr: {err}");
    assert!(project.read("a.py").contains("f(1, 2)"));
    assert!(project.read("b.py").contains("g(9)"));
}

#[test]
fn fix_single_call_singular_messages() {
    let project = Project::new().write("main.py", "def f(a: int) -> None: ...\nf(1)\n");
    let output = project.run(&["check", "--fix", "main.py"]);
    assert_eq!(code(&output), 0);
    let err = combined_output(&output);
    assert!(
        err.contains("Found 1 error (1 fixed, 0 remaining)."),
        "stderr: {err}"
    );
    assert_eq!(
        project.read("main.py"),
        "def f(a: int) -> None: ...\nf(a=1)\n"
    );
}

#[test]
fn fix_multiple_calls_and_files_plural_messages() {
    let project = Project::new()
        .write(
            "a.py",
            "def f(a: int, b: int) -> None: ...\nf(1, 2)\nf(3, 4)\n",
        )
        .write("b.py", "def g(a: int) -> None: ...\ng(9)\n");
    let output = project.run(&["check", "--fix", "a.py", "b.py"]);
    assert_eq!(code(&output), 0);
    let err = combined_output(&output);
    assert!(
        err.contains("Found 3 errors (3 fixed, 0 remaining)."),
        "stderr: {err}"
    );
    assert!(project.read("a.py").contains("f(a=1, b=2)"));
    assert!(project.read("b.py").contains("g(a=9)"));
}

const DATACLASS: &str =
    "from dataclasses import dataclass\n\n@dataclass\nclass D:\n    x: int\n    y: int\n\n";

#[test]
fn fix_reports_declined_when_no_fixes() {
    // Only a synthesized-constructor violation: the fixer declines it
    // (issue #29), so there is nothing to write, but it must still announce
    // the violation it left for `check` (issue #42). Singular wording.
    let project = Project::new().write("main.py", &format!("{DATACLASS}D(1, 2)\n"));
    let output = project.run(&["check", "--fix", "main.py"]);
    assert_eq!(code(&output), 1);
    let err = combined_output(&output);
    assert!(
        err.contains("Found 1 error (0 fixed, 1 remaining)."),
        "stderr: {err}"
    );
}

#[test]
fn fix_reports_declined_after_writing() {
    // One rewritable plain call plus two declined dataclass constructors:
    // `fix` writes the one and reports the two it left (issue #42). Plural
    // wording, and the declined note follows the write summary.
    let project = Project::new().write(
        "main.py",
        &format!("{DATACLASS}def f(a, b): ...\n\nf(1, 2)\nD(1, 2)\nD(3, 4)\n"),
    );
    let output = project.run(&["check", "--fix", "main.py"]);
    assert_eq!(code(&output), 1);
    let err = combined_output(&output);
    assert!(
        err.contains("Found 3 errors (1 fixed, 2 remaining)."),
        "stderr: {err}"
    );
    assert!(project.read("main.py").contains("f(a=1, b=2)"));
}

#[test]
fn fix_diff_reports_declined() {
    // `--diff` writes nothing but still reports the declined violation on
    // stderr (the patch owns stdout).
    let project = Project::new().write(
        "main.py",
        &format!("{DATACLASS}def f(a, b): ...\n\nf(1, 2)\nD(1, 2)\n"),
    );
    let output = project.run(&["check", "--diff", "main.py"]);
    assert_eq!(code(&output), 1);
    let patch = stdout(&output);
    assert!(patch.contains("+f(a=1, b=2)"), "patch: {patch}");
    assert!(
        !patch.contains("declined synthesized constructor"),
        "patch: {patch}"
    );
    let err = combined_output(&output);
    assert!(err.contains("Would fix 1 error."), "stderr: {err}");
    assert!(err.contains("1 error would remain."), "stderr: {err}");
}

#[test]
fn fix_synthesized_constructors_writes_synthesized_constructor() {
    let project = Project::new().write("main.py", &format!("{DATACLASS}D(1, 2)\n"));
    let output = project.run(&["check", "--fix", "--unsafe-fixes", "main.py"]);
    assert_eq!(code(&output), 0);
    let err = combined_output(&output);
    assert!(
        err.contains("Found 1 error (1 fixed, 0 remaining)."),
        "stderr: {err}"
    );
    assert!(project.read("main.py").contains("D(x=1, y=2)"));
}

#[test]
fn fix_synthesized_constructors_can_be_enabled_by_config() {
    let project = Project::new()
        .write(
            "pyproject.toml",
            "[project]\nname = \"t\"\nversion = \"0\"\n\n[tool.strict_kwargs]\nfix_synthesized_constructors = true\n",
        )
        .write("main.py", &format!("{DATACLASS}D(1, 2)\n"));
    let output = project.run(&["check", "--fix", "main.py"]);
    assert_eq!(code(&output), 0);
    let err = combined_output(&output);
    assert!(
        err.contains("Found 1 error (1 fixed, 0 remaining)."),
        "stderr: {err}"
    );
    assert!(project.read("main.py").contains("D(x=1, y=2)"));
}

#[test]
fn fix_diff_synthesized_constructors_previews_synthesized_constructor() {
    let project = Project::new().write("main.py", &format!("{DATACLASS}D(1, 2)\n"));
    let output = project.run(&["check", "--diff", "--unsafe-fixes", "main.py"]);
    assert_eq!(code(&output), 0);
    let patch = stdout(&output);
    assert!(patch.contains("+D(x=1, y=2)"), "patch: {patch}");
    assert!(project.read("main.py").contains("D(1, 2)"));
}

#[test]
fn fix_accepts_python_flag() {
    // `--python` is now accepted by `fix` (issue #42). This call is fully
    // resolvable by the built-in resolver, so the ty fallback never starts
    // and the flag value is irrelevant to the result — the point is that the
    // argument parses and the rewrite still happens.
    let project = Project::new()
        .write("pyvenv.cfg", "home = /usr/bin\n")
        .write("main.py", "def f(a: int) -> None: ...\nf(1)\n");
    let output = project.run(&["check", "--fix", "--python", ".", "main.py"]);
    assert_eq!(code(&output), 0);
    assert!(
        combined_output(&output).contains("1 fixed"),
        "stderr: {}",
        stderr(&output)
    );
    assert_eq!(
        project.read("main.py"),
        "def f(a: int) -> None: ...\nf(a=1)\n"
    );
}

#[test]
fn fix_elif_test_call_is_rewritten_exactly_once() {
    // Regression: the ruff visitor walked `elif` test expressions twice,
    // causing the fixer to insert `name=` twice and produce `name=name=value`
    // which fails to parse. Verify the rewrite is applied exactly once, and
    // that calls in `elif` bodies and `else` bodies are also rewritten (the
    // `else` clause has no test, exercising the `None` arm of the
    // `if let Some(clause_test)` branch in the `Stmt::If` handler).
    let source = "\
def f(a: int) -> None: ...

x = True
if x:
    pass
elif f(1):
    f(2)
else:
    f(3)
";
    let project = Project::new().write("main.py", source);
    let output = project.run(&["check", "--fix", "main.py"]);
    assert_eq!(code(&output), 0, "stderr: {}", stderr(&output));
    assert_eq!(
        project.read("main.py"),
        "\
def f(a: int) -> None: ...

x = True
if x:
    pass
elif f(a=1):
    f(a=2)
else:
    f(a=3)
"
    );
}

#[test]
fn fix_unparsable_file_is_fatal_exit_two() {
    let project = Project::new().write("broken.py", "def f(:\n");
    let output = project.run(&["check", "--fix", "broken.py"]);
    assert_eq!(code(&output), 2);
    assert!(stderr(&output).starts_with("error: "));
}

#[cfg(unix)]
#[test]
fn fix_write_failure_is_fatal_exit_two() {
    use std::os::unix::fs::PermissionsExt;

    let project = Project::new().write("main.py", "def f(a: int) -> None: ...\nf(1)\n");
    // A read-only file can still be replaced via rename, so make the project
    // directory non-writable to force staged fix bytes to fail.
    let mut dir_perms = std::fs::metadata(&project.root)
        .expect("metadata")
        .permissions();
    dir_perms.set_mode(0o555);
    std::fs::set_permissions(&project.root, dir_perms.clone()).expect("chmod project dir");

    let output = project.run(&["check", "--fix", "main.py"]);

    dir_perms.set_mode(0o755);
    std::fs::set_permissions(&project.root, dir_perms).expect("restore project dir");

    assert_eq!(code(&output), 2);
    assert!(
        stderr(&output).starts_with("error: "),
        "stderr: {}",
        stderr(&output)
    );
}

// A return-typed method call that requires inference.
const TY_DEFERRED: &str =
    "class A:\n    def m(self, a: int) -> None: ...\n\ndef make() -> A:\n    return A()\n\nmake().m(1)\n";

// Inherited methods remain resolvable with no external executables.
const BUILTIN_INHERITED_METHOD: &str =
    "class A:\n    def m(self, a: int) -> None: ...\n\nclass B(A):\n    pass\n\nB().m(1)\n";

// Literal receivers and assignments work with no external executables.
const BUILTIN_LITERAL_METHODS: &str = r#"
"abc".encode()
b"abc".decode()
(1).to_bytes()
[].append(1)
(1,).index(1)
{}.get("x")
{1}.add(1)

s = "abc"
s.upper()
b: bytes = b"abc"
b.decode()
n = 1
n.to_bytes()
xs: list[int] = []
xs.append(1)
"#;

const BUILTIN_METHOD_LOCAL_HELPER: &str = "\
class TestCase:
    def test_something(self) -> None:
        def check(actual: int) -> None:
            ...

        check(1)
";

#[test]
fn check_inherited_method_without_external_ty_uses_builtin_resolution() {
    let project = Project::new().write("main.py", BUILTIN_INHERITED_METHOD);
    let output = project.run_without_ty(&["check", "main.py"]);
    assert_eq!(code(&output), 1, "stderr: {}", stderr(&output));
    let err = combined_output(&output);
    assert!(err.contains("Too many positional"), "stderr: {err}");
}

#[test]
fn check_literal_methods_without_external_ty_use_builtin_resolution() {
    let project = Project::new().write("main.py", BUILTIN_LITERAL_METHODS);
    let output = project.run_without_ty(&["check", "main.py"]);
    assert_eq!(code(&output), 0, "stderr: {}", stderr(&output));
}

#[test]
fn check_method_local_helper_without_external_ty_uses_builtin_resolution() {
    let project = Project::new().write("main.py", BUILTIN_METHOD_LOCAL_HELPER);
    let output = project.run_without_ty(&["check", "main.py"]);
    assert_eq!(code(&output), 1, "stderr: {}", stderr(&output));
    let err = combined_output(&output);
    assert!(err.contains("Too many positional"), "stderr: {err}");
}

#[test]
fn embedded_inference_works_without_an_external_ty_executable() {
    let project = Project::new().write("main.py", TY_DEFERRED);
    let output = project.run_without_ty(&["check", "main.py"]);
    assert_eq!(code(&output), 1, "stderr: {}", stderr(&output));
    assert!(combined_output(&output).contains("Too many positional"));
    let output = project.run_without_ty(&["check", "--fix", "main.py"]);
    assert_eq!(code(&output), 0, "stderr: {}", stderr(&output));
    assert!(project.read("main.py").contains("m(a=1)"));
}

#[cfg(target_os = "linux")]
#[test]
fn bundled_inference_failure_is_fatal_and_does_not_rewrite_source() {
    use std::os::unix::ffi::OsStringExt;

    let project = Project::new();
    // Linux filenames can be non-UTF8, but ty's project paths must be UTF8.
    // A real initialization failure must abort instead of reporting clean.
    let root = project
        .root
        .join(std::ffi::OsString::from_vec(b"project-\xff".to_vec()));
    std::fs::create_dir(&root).expect("mkdir non-UTF8 root");
    let path = root.join("main.py");
    std::fs::write(&path, TY_DEFERRED).expect("write source");
    for args in [&["check"][..], &["check", "--fix"][..]] {
        let output = Command::new(BIN)
            .args(args)
            .arg("--project-root")
            .arg(&root)
            .arg(&path)
            .env_remove(CACHE_DIR_ENV_VAR)
            .output()
            .expect("spawn strict-kwargs");
        assert_eq!(code(&output), 2, "stderr: {}", stderr(&output));
        assert!(stderr(&output).contains("bundled ty inference engine"));
        assert_eq!(
            std::fs::read_to_string(&path).expect("read source"),
            TY_DEFERRED
        );
    }
}

#[test]
fn help_flag_succeeds() {
    // Exercises clap's generated help path (process exits 0 before `run`).
    let output = Command::new(BIN).arg("--help").output().expect("spawn");
    assert_eq!(code(&output), 0);
    assert!(stdout(&output).contains("strict-kwargs"));
    assert!(Path::new(BIN).exists());
}

#[test]
fn explicit_parameter_kinds_checks_written_signatures() {
    let project = Project::new().write(
        "main.py",
        r"import typing as t
from typing_extensions import override as implements
from builtins import staticmethod as static

def guard(value, /):
    return value

def keyword(*, value):
    return value

def variadic(*args, **kwargs):
    pass

def ambiguous(value, /, optional=0, *args, named=False, **kwargs):
    pass

ambiguous(1, optional=2)

async def fetch(url):
    pass

def outer():
    if False:
        def inner(value):
            pass
    return lambda left, /, right: left + right

class Handler:
    def __init__(self, value):
        pass

    def __getitem__(self, key):
        pass

    def __call__(self, /, value):
        pass

    def handle(receiver, *, value):
        pass

    @classmethod
    def from_value(receiver, value):
        pass

    @staticmethod
    def validate(value):
        pass

    @static
    def validate_alias(value):
        pass

    @implements
    def external(self, value):
        pass

    @t.override
    def inherited(self, value):
        pass

def override(function, /):
    return function

class Local:
    @override
    def helper(self, value):
        pass
",
    );
    let default = project.run(&["check"]);
    assert_eq!(code(&default), 0, "{}", stdout(&default));
    let checked = project.run(&[
        "check",
        "--require-explicit-parameter-kinds",
        "--output-format",
        "json",
    ]);
    assert_eq!(code(&checked), 1, "{}", stderr(&checked));
    let findings: Vec<serde_json::Value> = serde_json::from_slice(&checked.stdout).expect("JSON");
    let actual: Vec<_> = findings
        .iter()
        .map(|finding| {
            assert_eq!(finding["code"], "KW003");
            assert!(finding.get("callee").is_none());
            (
                finding["location"]["row"].as_u64().expect("row"),
                finding["message"]
                    .as_str()
                    .expect("message")
                    .split_once(": ")
                    .expect("parameter names")
                    .1,
            )
        })
        .collect();
    assert_eq!(
        actual,
        [
            (14, "optional"),
            (19, "url"),
            (24, "value"),
            (26, "right"),
            (29, "value"),
            (35, "value"),
            (42, "value"),
            (46, "value"),
            (50, "value"),
            (66, "value"),
        ]
    );
}

#[test]
fn explicit_parameter_kinds_supports_exemptions_and_cached_diagnostics() {
    let source = r"def callback(event):  # noqa: KW003
    pass

def exempt(value):
    pass

def f(a, b):  # noqa: KW001
    pass

f(1, 2)  # noqa: KW003

def valid(value, /):  # noqa: KW001, KW003
    pass
";
    let project = Project::new()
        .write(
            "pyproject.toml",
            r#"[tool.strict_kwargs]
require_explicit_parameter_kinds = true
ignore_definitions = ["main.exempt"]
error_on_unused_noqa = true
"#,
        )
        .write("main.py", source);
    let args = ["check", "--cache-dir", ".cache", "--output-format", "json"];
    let cold = project.run(&args);
    assert_eq!(code(&cold), 1, "{}", stderr(&cold));
    assert!(project.path(".cache/diagnostics.json").is_file());
    let warm = project.run(&args);
    assert_eq!(code(&warm), 1, "{}", stderr(&warm));
    assert_eq!(cold.stdout, warm.stdout);
    let findings: Vec<serde_json::Value> = serde_json::from_slice(&cold.stdout).expect("JSON");
    let actual: Vec<_> = findings
        .iter()
        .map(|finding| {
            (
                finding["location"]["row"].as_u64().expect("row"),
                finding["code"].as_str().expect("code"),
            )
        })
        .collect();
    assert_eq!(
        actual,
        [
            (7, "KW003"),
            (7, "KW002"),
            (10, "KW001"),
            (10, "KW002"),
            (12, "KW002"),
            (12, "KW002")
        ]
    );
    assert!(findings[4]["message"].as_str().unwrap().contains("KW001"));
    assert!(findings[5]["message"].as_str().unwrap().contains("KW003"));

    let diff = project.run(&["check", "--diff"]);
    assert_eq!(code(&diff), 1);
    assert!(stdout(&diff).contains("+f(a=1, b=2)"));
    assert!(stderr(&diff).contains("1 error would remain."));
    assert_eq!(project.read("main.py"), source);

    let fixed = project.run(&["check", "--fix"]);
    assert_eq!(code(&fixed), 1);
    assert_eq!(
        project.read("main.py"),
        source.replace("f(1, 2)", "f(a=1, b=2)")
    );
    assert!(stdout(&fixed).contains("1 fixed, 1 remaining"));
}

#[test]
fn explicit_parameter_kinds_resolves_decorators_in_their_lexical_scope() {
    let project = Project::new().write(
        "main.py",
        r"import builtins as b
import functools
from functools import wraps
from typing import override
from .local import other

def wrap[T](func: T, /) -> T:
    return func

def outer():
    from typing_extensions import override as implements

    @wrap
    class Container[T](object):
        override = wrap

        class Nested:
            @override
            def external(self, value):
                pass

            @implements
            def another_external(self, value):
                pass

            @b.staticmethod
            def convert(value):
                pass

            @b.staticmethod
            def __new__(cls, value):
                pass

            @functools.cache
            def cached(self, value):
                pass

            @other()
            def decorated(self, value):
                pass

            def __private(self, value):
                pass

            fallback = lambda: None
",
    );
    let checked = project.run(&["check", "--require-explicit-parameter-kinds"]);
    assert_eq!(code(&checked), 1, "{}", stderr(&checked));
    let printed = stdout(&checked);
    for line in [27, 31, 35, 39, 42] {
        assert!(
            printed.contains(&format!("main.py:{line}:17: KW003")),
            "{printed}"
        );
    }
    assert!(printed.contains("Found 5 errors."), "{printed}");
}

#[test]
fn explicit_parameter_paths_only_limit_definition_checks() {
    let project = Project::new()
        .write(
            "pyproject.toml",
            r#"[tool.strict_kwargs]
require_explicit_parameter_kinds = true
definition_paths = ["./src", "entry.py"]
error_on_unused_noqa = true
"#,
        )
        .write("src/main.py", "def configure(value):\n    pass\n")
        .write("entry.py", "def run(count):\n    pass\n")
        .write(
            "src_extra/demo.py",
            "def helper(value):\n    pass\n\nhelper(1)\n",
        )
        .write(
            "other.py",
            "def valid(*, value):  # noqa: KW003\n    pass\n",
        );

    for files in [
        &[][..],
        &["src/main.py", "entry.py", "src_extra/demo.py", "other.py"][..],
    ] {
        let mut args = vec!["check", "--output-format", "json"];
        args.extend_from_slice(files);
        let checked = project.run(&args);
        assert_eq!(code(&checked), 1, "{}", stderr(&checked));
        let findings: Vec<serde_json::Value> =
            serde_json::from_slice(&checked.stdout).expect("JSON");
        assert_eq!(findings.len(), 3, "{findings:?}");
        for (path, code) in [
            ("entry.py", "KW003"),
            ("src/main.py", "KW003"),
            ("src_extra/demo.py", "KW001"),
        ] {
            assert!(
                findings.iter().any(|finding| {
                    finding["code"] == code
                        && Path::new(finding["filename"].as_str().expect("filename"))
                            .ends_with(path)
                }),
                "{findings:?}"
            );
        }
    }
}

#[test]
fn keyword_only_dataclasses_check_generated_fields_independently() {
    let source = r"import builtins as py
import dataclasses as dc
import typing as types
from builtins import object as BaseObject
from dataclasses import InitVar, KW_ONLY as Marker, dataclass as record, field as member
from typing import ClassVar as Shared

@record(frozen=True)
class Page:
    total: int

Page(total=3)

@dc.dataclass(kw_only=True)
class KeywordOnly(BaseObject):
    total: int
    defaulted: list = list()
    explicit_keyword: int = member(kw_only=True)

@record(kw_only=True)
class Override:
    total: int = member(kw_only=False)
    computed: int = member(init=False, kw_only=False)

@record
class Mixed:
    before: InitVar[int]
    marker: Marker
    after: int
    class_var: Shared[int] = 2

@record
class ExplicitField:
    only: int = dc.field(kw_only=True)
    excluded: int = dc.field(init=False)
    split: int
    split = member(kw_only=True)
    early = member(kw_only=True)
    early: int
    (unannotated): int
    namespace.attribute: int
    namespace.definition = member(kw_only=True)
    repeated: int
    repeated: types.ClassVar[int] = 1
    reassigned: int = member(kw_only=False)
    reassigned = member(init=False)

@record
class Quoted:
    shared: 'Shared[int]' = 1
    also_shared: 'dc' = 2
    marker: 'dc.KW_ONLY'
    only: int

@record
class QuotedBareMarker:
    sentinel: 'Marker'
    only: int

@record(init=False)
class Disabled:
    inherited: int

@record(kw_only=True)
class Child(Disabled, py.object):
    own: int

@record
class Replace(Disabled):
    inherited: Shared[int] = 1

@record
class Explicit:
    field: int

    def __init__(self, field):
        self.field = field

def unrelated(value):
    return value

unrelated_lambda = lambda value: value

class Namespace:
    @record
    class Base:
        in_namespace: int

alias = Namespace.Base
decorate = Namespace.decorator = dc.dataclass

@decorate(kw_only=True)
class FromNamespace(alias):
    new: int
";
    let project = Project::new().write("main.py", source);
    let default = project.run(&["check"]);
    assert_eq!(code(&default), 0, "{}", stdout(&default));

    let checked = project.run(&[
        "check",
        "--require-keyword-only-dataclasses",
        "--error-on-unused-noqa",
        "--output-format",
        "json",
    ]);
    assert_eq!(code(&checked), 1, "{}", stderr(&checked));
    let findings: Vec<serde_json::Value> = serde_json::from_slice(&checked.stdout).expect("JSON");
    let actual: Vec<_> = findings
        .iter()
        .map(|finding| {
            assert_eq!(finding["code"], "KW004");
            assert!(finding.get("callee").is_none());
            let row = finding["location"]["row"].as_u64().expect("row");
            let definition = source
                .lines()
                .nth(usize::try_from(row - 1).unwrap())
                .unwrap();
            (
                definition.trim(),
                finding["message"]
                    .as_str()
                    .unwrap()
                    .strip_prefix("Make dataclass initializer fields keyword-only: ")
                    .unwrap(),
            )
        })
        .collect();
    assert_eq!(
        actual,
        [
            ("class Page:", "total"),
            ("class Override:", "total"),
            ("class Mixed:", "before"),
            ("class Quoted:", "also_shared"),
            ("class Child(Disabled, py.object):", "inherited"),
            ("class Base:", "in_namespace"),
            ("class FromNamespace(alias):", "in_namespace"),
        ]
    );
}

#[test]
fn keyword_only_dataclasses_follow_local_mro_and_skip_dynamic_shapes() {
    let source = r"from dataclasses import dataclass, field
from external import Imported

@dataclass(kw_only=True)
class Root:
    shared: int

class Left(Root):
    pass

@dataclass
class Right(Root):
    shared: int
    right: int

@dataclass(kw_only=True)
class Diamond(Left, Right):
    own: int

@dataclass(kw_only=True)
class Reversed(Right, Left):
    own: int

@dataclass
class Unknown(Imported):
    field: int

@dataclass(kw_only=dynamic)
class UnknownDecoratorOption:
    field: int

@dataclass(**options)
class UnknownDecorator:
    field: int

@dataclass
class UnknownFieldOption:
    field: int = field(init=dynamic)

@dataclass
class UnknownFieldOptions:
    field: int = field(**options)

@dataclass
class UnpackedFieldArguments:
    field: int = field(*args)

@dataclass
class UnknownKeywordOnly:
    field: int = field(kw_only=dynamic)

@dataclass
@dataclass
class DoubleDecorated:
    field: int

@dataclass
class Conditional:
    if condition:
        field: int
    own: int

@dataclass
class BadMro(Left, Left):
    field: int

@dataclass
class HasMetaclass(metaclass=Meta):
    field: int

def custom(cls, /):
    return cls

@custom
@dataclass
class Stacked:
    field: int

dataclass = custom

@dataclass
class Shadowed:
    value: int
";
    let project = Project::new().write("main.py", source);
    let output = project.run(&[
        "check",
        "--require-keyword-only-dataclasses",
        "--output-format",
        "json",
    ]);
    assert_eq!(code(&output), 1, "{}", stderr(&output));
    let findings: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).expect("JSON");
    let actual: Vec<_> = findings
        .iter()
        .map(|finding| {
            let row = finding["location"]["row"].as_u64().unwrap();
            let definition = source
                .lines()
                .nth(usize::try_from(row - 1).unwrap())
                .unwrap();
            (
                definition,
                finding["message"]
                    .as_str()
                    .unwrap()
                    .split_once(": ")
                    .unwrap()
                    .1,
            )
        })
        .collect();
    assert_eq!(
        actual,
        [
            ("class Right(Root):", "shared, right"),
            ("class Diamond(Left, Right):", "right"),
            ("class Reversed(Right, Left):", "shared, right"),
        ]
    );
}

#[test]
fn keyword_only_dataclasses_support_config_noqa_cache_and_fix_modes() {
    let source = r"from dataclasses import dataclass

@dataclass
class Allowed:  # noqa: KW003, KW004
    value: int

@dataclass(kw_only=True)
class Unused:  # noqa: KW004
    value: int

@dataclass
class Exempt:
    value: int

@dataclass
class Reported:
    value: int
";
    let project = Project::new()
        .write(
            "pyproject.toml",
            r#"[tool.strict_kwargs]
require_explicit_parameter_kinds = true
require_keyword_only_dataclasses = true
definition_paths = ["src"]
ignore_definitions = ["main.Exempt"]
error_on_unused_noqa = true
src = ["src"]
"#,
        )
        .write("src/main.py", source)
        .write("outside.py", source);
    let args = ["check", "--cache-dir", ".cache", "--output-format", "json"];
    let cold = project.run(&args);
    assert_eq!(code(&cold), 1, "{}", stderr(&cold));
    assert!(project.path(".cache/diagnostics.json").is_file());
    let warm = project.run(&args);
    assert_eq!(cold.stdout, warm.stdout);
    let findings: Vec<serde_json::Value> = serde_json::from_slice(&cold.stdout).expect("JSON");
    let actual: Vec<_> = findings
        .iter()
        .map(|finding| {
            (
                finding["code"].as_str().unwrap(),
                finding["message"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        actual,
        [
            ("KW002", "Unused `noqa` directive (unused: `KW003`)"),
            ("KW002", "Unused `noqa` directive (unused: `KW004`)"),
            (
                "KW004",
                "Make dataclass initializer fields keyword-only: value"
            ),
        ]
    );
    assert!(findings.iter().all(|finding| {
        Path::new(finding["filename"].as_str().unwrap()).ends_with(Path::new("src").join("main.py"))
    }));

    for mode in ["--diff", "--fix"] {
        let output = project.run(&["check", mode]);
        assert_eq!(code(&output), 1, "{}", stderr(&output));
        assert_eq!(project.read("src/main.py"), source);
    }
}

#[test]
fn explicit_rule_selection_controls_diagnostics_and_fixes() {
    let source = r"from dataclasses import dataclass

@dataclass
class Page:
    total: int

def add(left, right):
    return left + right

Page(total=3)
add(1, 2)
";
    let project = Project::new().write("main.py", source).write(
        "pyproject.toml",
        r#"[tool.strict_kwargs]
select = ["KW004"]
require_explicit_parameter_kinds = true
"#,
    );
    let check = ["check", "--cache-dir", ".cache", "--output-format", "json"];
    let result = project.run(&check);
    assert_eq!(code(&result), 1, "{}", stderr(&result));
    let findings: Vec<serde_json::Value> = serde_json::from_slice(&result.stdout).expect("JSON");
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0]["code"], "KW004");
    assert_eq!(project.run(&check).stdout, result.stdout);

    let selected = project.run(&[
        "check",
        "--cache-dir",
        ".cache",
        "--output-format",
        "json",
        "--select",
        "KW001,KW003",
    ]);
    assert_eq!(code(&selected), 1, "{}", stderr(&selected));
    let findings: Vec<serde_json::Value> = serde_json::from_slice(&selected.stdout).expect("JSON");
    assert_eq!(findings.len(), 2);
    assert_eq!(findings[0]["code"], "KW003");
    assert_eq!(findings[1]["code"], "KW001");

    let fixed = project.run(&["check", "--fix"]);
    assert_eq!(code(&fixed), 1);
    assert!(stdout(&fixed).contains("1 remaining"));
    assert_eq!(project.read("main.py"), source);

    let diff = project.run(&["check", "--diff", "--select", "KW001"]);
    assert_eq!(code(&diff), 0, "{}", stderr(&diff));
    assert!(stdout(&diff).contains("+add(left=1, right=2)"));
    assert_eq!(project.read("main.py"), source);
}

#[test]
fn unused_noqa_reports_only_directives_for_selected_rules() {
    let project = Project::new()
        .write(
            "main.py",
            r"from dataclasses import dataclass

@dataclass
class Page:  # noqa: KW004
    total: int

@dataclass(kw_only=True)
class Valid:  # noqa: KW001, KW003, KW004
    total: int
",
        )
        .write(
            "pyproject.toml",
            r#"[tool.strict_kwargs]
select = ["KW002", "KW004"]
"#,
        );
    let result = project.run(&["check", "--output-format", "json"]);
    assert_eq!(code(&result), 1, "{}", stderr(&result));
    let findings: Vec<serde_json::Value> = serde_json::from_slice(&result.stdout).expect("JSON");
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0]["code"], "KW002");
    assert!(findings[0]["message"].as_str().unwrap().contains("KW004"));

    let selected = project.run(&["check", "--select", "KW002"]);
    assert_eq!(code(&selected), 0, "{}", stdout(&selected));
    let selected = project.run(&["check", "--select", "KW004", "--select", "KW003"]);
    assert_eq!(code(&selected), 0, "{}", stdout(&selected));
}

#[test]
fn rule_prefix_and_all_select_every_matching_rule() {
    let project = Project::new()
        .write(
            "main.py",
            r"from dataclasses import dataclass

@dataclass
class Page:
    total: int

def add(left, right):
    return left + right

Page(total=3)  # noqa: KW001
add(1, 2)
",
        )
        .write(
            "pyproject.toml",
            "[tool.strict_kwargs]\nselect = [\"KW00\", \"KW004\"]\n",
        );
    let result = project.run(&["check", "--output-format", "json"]);
    assert_eq!(code(&result), 1, "{}", stderr(&result));
    let findings: Vec<serde_json::Value> = serde_json::from_slice(&result.stdout).expect("JSON");
    let mut codes: Vec<_> = findings
        .iter()
        .map(|finding| finding["code"].as_str().expect("rule code"))
        .collect();
    codes.sort_unstable();
    assert_eq!(codes, ["KW001", "KW002", "KW003", "KW004"]);

    let all = project.run(&["check", "--output-format", "json", "--select", "ALL"]);
    assert_eq!(code(&all), 1, "{}", stderr(&all));
    assert_eq!(all.stdout, result.stdout);
}

#[test]
fn explicit_rule_selection_rejects_unmatched_selectors_and_accepts_an_empty_list() {
    let project = Project::new()
        .write(
            "main.py",
            "def add(left, right):\n    return left + right\nadd(1, 2)\n",
        )
        .write("pyproject.toml", "[tool.strict_kwargs]\nselect = []\n");
    assert_eq!(code(&project.run(&["check"])), 0);
    for selector in ["KW999", "KW9", "KW*", ""] {
        let cli = project.run(&["check", "--select", selector]);
        assert_eq!(code(&cli), 2);
        assert!(stderr(&cli).contains(&format!("unknown rule selector {selector:?}")));

        let invalid = Project::new().write("main.py", "").write(
            "pyproject.toml",
            &format!("[tool.strict_kwargs]\nselect = [{selector:?}]\n"),
        );
        let config = invalid.run(&["check"]);
        assert_eq!(code(&config), 2);
        assert!(stderr(&config).contains(&format!("unknown rule selector {selector:?}")));
    }
}

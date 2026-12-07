//! Auto-fix: rewrite positional call arguments to keyword arguments.
//!
//! Violation detection is shared with the checker (see [`crate::check`]); this
//! module only models the resulting source edits and renders them, either
//! applied in place or as a unified diff.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use owo_colors::OwoColorize as _;
use serde::{Deserialize, Serialize};

const FIX_JOURNAL_PREFIX: &str = ".strict-kwargs-fix-journal-";

#[derive(Debug, Serialize, Deserialize)]
struct FixJournal {
    committed: bool,
    entries: Vec<JournalEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct JournalEntry {
    destination: PathBuf,
    staged: PathBuf,
    backup: PathBuf,
    /// Digest of the bytes this transaction wrote to `destination`. Recovery
    /// rolls an entry back only while the destination still holds them, so a
    /// journal that outlives its crash cannot discard newer content
    /// (issue #1117). A journal written before this field existed digests to
    /// `0`, which matches nothing, so it is cleaned up rather than applied.
    #[serde(default)]
    fixed_digest: u64,
}

/// Stable digest of a file's bytes, used to recognise the content a fix
/// transaction wrote.
fn content_digest(bytes: &[u8]) -> u64 {
    let mut hasher = crate::cache::FnvHasher::new();
    hasher.write_bytes(bytes);
    hasher.finish()
}

/// Fix categories a caller may opt into explicitly.
#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
pub struct FixOptIns {
    /// Rewrite dataclass and `NamedTuple` constructors whose signatures were
    /// synthesized from class fields.
    pub synthesized_constructors: bool,
}

/// Why a detected violation was deliberately left untouched by the fixer.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum DeclinedFixReason {
    /// A constructor signature was synthesized from dataclass / namedtuple
    /// fields; safe mode keeps those calls unchanged.
    SynthesizedConstructor,
    /// An overloaded call could not be narrowed to one safe parameter-name
    /// mapping at the call site.
    UnresolvedOverload,
    /// `ty` reported more than one callable hover signature.
    AmbiguousTyHover,
    /// `ty` could only resolve the call via goto-definition, not a concrete
    /// call-site hover signature suitable for rewriting.
    TyDefinitionOnly,
    /// The call uses `*args` or `**kwargs`, so local argument positions are not
    /// enough to build a sound keyword rewrite.
    UnsafeCallSiteUnpacking,
    /// The resolved signature or argument shape cannot be represented safely
    /// as a keyword rewrite.
    UnsupportedSignatureShape,
    /// Changing a parameter kind changes which calls a signature accepts.
    DefinitionParameterKinds,
    /// Keyword-only dataclass fields require a class definition edit.
    DataclassFieldKinds,
}

impl DeclinedFixReason {
    const ORDERED: [Self; 8] = [
        Self::SynthesizedConstructor,
        Self::UnresolvedOverload,
        Self::AmbiguousTyHover,
        Self::TyDefinitionOnly,
        Self::UnsafeCallSiteUnpacking,
        Self::UnsupportedSignatureShape,
        Self::DefinitionParameterKinds,
        Self::DataclassFieldKinds,
    ];

    /// Practical label shown in CLI output.
    #[must_use]
    #[cfg(test)]
    const fn label(self) -> &'static str {
        match self {
            Self::SynthesizedConstructor => "synthesized constructor",
            Self::UnresolvedOverload => "unresolved overload",
            Self::AmbiguousTyHover => "ambiguous ty hover",
            Self::TyDefinitionOnly => "ty/goto-definition-only resolution",
            Self::UnsafeCallSiteUnpacking => "unsafe call-site unpacking",
            Self::UnsupportedSignatureShape => "unsupported signature shape",
            Self::DefinitionParameterKinds => "parameter kinds require a signature edit",
            Self::DataclassFieldKinds => "dataclass field kinds require a class edit",
        }
    }
}

/// Count for one declined fix category.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct DeclinedFixReasonCount {
    /// Declined rewrite category.
    pub reason: DeclinedFixReason,
    /// Number of violations declined for this category.
    pub count: usize,
}

pub fn declined_fix_reason_counts(reasons: &[DeclinedFixReason]) -> Vec<DeclinedFixReasonCount> {
    DeclinedFixReason::ORDERED
        .into_iter()
        .filter_map(|reason| {
            let count = reasons.iter().filter(|&&r| r == reason).count();
            (count > 0).then_some(DeclinedFixReasonCount { reason, count })
        })
        .collect()
}

/// A single source insertion: `text` is spliced in at byte offset `at`.
///
/// The fixer only ever *inserts* (`name=` before an argument), so it never
/// changes the file's line count — a property the diff renderer relies on.
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct Insertion {
    pub at: usize,
    pub text: String,
}

/// A file the fixer would rewrite.
#[derive(Debug, Clone)]
pub struct FileFix {
    /// Path of the rewritten file.
    pub path: PathBuf,
    /// Original source.
    pub original: String,
    /// Source after applying every fix.
    pub fixed: String,
    /// Number of call sites rewritten.
    pub count: usize,
}

impl FileFix {
    /// Write this fix while preserving the source file's declared encoding.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the original file cannot be read, the fixed
    /// text cannot be represented in its original encoding, the file changed
    /// after this fix was planned, or the rewritten bytes cannot be written.
    #[cfg(test)]
    fn write_preserving_encoding(&self) -> std::io::Result<()> {
        let original_bytes = std::fs::read(&self.path)?;
        ensure_source_is_current(self, &original_bytes)?;
        let fixed_bytes = crate::source::encode_python_source(&original_bytes, &self.fixed)
            .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidData, message))?;
        std::fs::write(&self.path, fixed_bytes)
    }
}

/// Write all fixes as one recoverable operation.
///
/// Every source is read and encoded before the first destination is changed.
/// If a later write fails, previously written files are restored from their
/// original bytes before the error is returned.
///
/// # Errors
///
/// Returns an I/O error when a source cannot be read or encoded, or when a
/// destination cannot be written.
pub fn write_all_preserving_encoding(fixes: &[FileFix]) -> std::io::Result<()> {
    recover_fix_transactions(fixes)?;
    let prepared: Vec<(PathBuf, Vec<u8>, Vec<u8>)> = fixes
        .iter()
        .map(|fix| {
            let original = std::fs::read(&fix.path)?;
            ensure_source_is_current(fix, &original)?;
            let fixed_bytes = crate::source::encode_python_source(&original, &fix.fixed)
                .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidData, message))?;
            Ok((fix.path.clone(), original, fixed_bytes))
        })
        .collect::<std::io::Result<_>>()?;

    if prepared.is_empty() {
        return Ok(());
    }
    commit_prepared_fixes(&prepared)
}

#[cfg_attr(coverage, coverage(off))]
fn fix_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

#[cfg_attr(coverage, coverage(off))]
fn commit_prepared_fixes(prepared: &[(PathBuf, Vec<u8>, Vec<u8>)]) -> std::io::Result<()> {
    let transaction = format!("{}-{}", std::process::id(), unique_transaction_suffix());
    let mut entries: Vec<JournalEntry> = Vec::with_capacity(prepared.len());
    for (index, (destination, _, fixed)) in prepared.iter().enumerate() {
        let parent = fix_parent(destination);
        let staged = parent.join(format!(".strict-kwargs-fix-{transaction}-{index}.new"));
        let backup = parent.join(format!(".strict-kwargs-fix-{transaction}-{index}.old"));
        let stage_result = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staged)?;
            file.write_all(fixed)?;
            file.set_permissions(std::fs::metadata(destination)?.permissions())?;
            file.sync_all()
        })();
        if let Err(error) = stage_result {
            let _ = std::fs::remove_file(&staged);
            for entry in &entries {
                let _ = std::fs::remove_file(&entry.staged);
            }
            return Err(error);
        }
        entries.push(JournalEntry {
            destination: destination.clone(),
            staged,
            backup,
            fixed_digest: content_digest(fixed),
        });
    }

    let first_parent = fix_parent(&prepared[0].0);
    let journal_path = first_parent.join(format!("{FIX_JOURNAL_PREFIX}{transaction}.json"));
    let mut journal = FixJournal {
        committed: false,
        entries,
    };
    if let Err(error) = write_journal(&journal_path, &journal) {
        for entry in &journal.entries {
            let _ = std::fs::remove_file(&entry.staged);
        }
        return Err(error);
    }

    let result = (|| {
        for entry in &journal.entries {
            std::fs::rename(&entry.destination, &entry.backup)?;
            std::fs::rename(&entry.staged, &entry.destination)?;
            sync_parent(&entry.destination)?;
        }
        journal.committed = true;
        write_journal(&journal_path, &journal)?;
        cleanup_committed_transaction(&journal, &journal_path)
    })();
    if result.is_err() {
        let _ = recover_journal(&journal_path);
    }
    result
}

#[cfg_attr(coverage, coverage(off))]
fn unique_transaction_suffix() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos())
}

#[cfg_attr(coverage, coverage(off))]
fn write_journal(path: &Path, journal: &FixJournal) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(journal)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let temporary = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    std::fs::rename(&temporary, path)?;
    sync_parent(path)
}

#[cfg_attr(coverage, coverage(off))]
fn sync_parent(path: &Path) -> std::io::Result<()> {
    // Windows rejects directory handles opened for syncing.
    #[cfg(windows)]
    {
        let _ = path;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::fs::File::open(fix_parent(path))?.sync_all()
    }
}

#[cfg_attr(coverage, coverage(off))]
fn recover_fix_transactions(fixes: &[FileFix]) -> std::io::Result<()> {
    let paths = fixes.iter().map(|fix| fix.path.clone()).collect::<Vec<_>>();
    recover_fix_journals(&paths)
}

/// Resolve any fix journal left in the directories holding `paths`.
///
/// Call this over *every* file a run analyzes, before analysis. Recovering
/// only over files with pending fixes let a journal outlive the crash that
/// wrote it: the rerun reads the already-written file from disk, so it plans
/// no fix for it, so its directory is never scanned. The journal then waited
/// for an unrelated fix in that directory and rolled back over whatever the
/// file had become (issue #1117).
///
/// # Errors
///
/// Returns an I/O error when a directory cannot be listed or a journal cannot
/// be read, rolled back, or removed.
#[cfg_attr(coverage, coverage(off))]
#[expect(
    clippy::redundant_pub_crate,
    reason = "Hawk requires explicit visibility even inside private modules"
)]
pub(super) fn recover_fix_journals(paths: &[PathBuf]) -> std::io::Result<()> {
    let mut parents = paths
        .iter()
        .map(|path| fix_parent(path).to_path_buf())
        .collect::<Vec<_>>();
    parents.sort();
    parents.dedup();
    for parent in parents {
        for entry in std::fs::read_dir(parent)? {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
                && path
                    .file_name()
                    .and_then(std::ffi::OsStr::to_str)
                    .is_some_and(|name| name.starts_with(FIX_JOURNAL_PREFIX))
            {
                recover_journal(&path)?;
            }
        }
    }
    Ok(())
}

/// Whether `entry`'s backup must be restored over its destination.
///
/// A missing destination means the transaction was interrupted between moving
/// the original aside and moving the staged file into place, so the backup is
/// the only surviving copy and restoring it is mandatory. Otherwise the backup
/// is restored only while the destination still holds exactly what this
/// transaction wrote.
#[cfg_attr(coverage, coverage(off))]
fn backup_must_be_restored(entry: &JournalEntry) -> std::io::Result<bool> {
    match std::fs::read(&entry.destination) {
        Ok(current) => Ok(content_digest(&current) == entry.fixed_digest),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

#[cfg_attr(coverage, coverage(off))]
fn recover_journal(path: &Path) -> std::io::Result<()> {
    let journal: FixJournal = serde_json::from_slice(&std::fs::read(path)?)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    if journal.committed {
        return cleanup_committed_transaction(&journal, path);
    }
    for entry in journal.entries.iter().rev() {
        if entry.backup.exists() {
            // Roll back while the destination is missing, or still holds
            // exactly what this transaction wrote. A journal that survived its
            // crash could otherwise reach a file the user has since edited and
            // silently discard that work (issue #1117); in that case the file
            // is left alone and the backup is dropped.
            if backup_must_be_restored(entry)? {
                if entry.destination.exists() {
                    std::fs::remove_file(&entry.destination)?;
                }
                std::fs::rename(&entry.backup, &entry.destination)?;
                sync_parent(&entry.destination)?;
            } else {
                std::fs::remove_file(&entry.backup)?;
            }
        }
        if entry.staged.exists() {
            std::fs::remove_file(&entry.staged)?;
        }
    }
    std::fs::remove_file(path)?;
    sync_parent(path)
}

#[cfg_attr(coverage, coverage(off))]
fn cleanup_committed_transaction(journal: &FixJournal, path: &Path) -> std::io::Result<()> {
    for entry in &journal.entries {
        if entry.backup.exists() {
            std::fs::remove_file(&entry.backup)?;
        }
        if entry.staged.exists() {
            std::fs::remove_file(&entry.staged)?;
        }
    }
    std::fs::remove_file(path)?;
    sync_parent(path)
}

#[cfg_attr(coverage, coverage(off))]
fn ensure_source_is_current(fix: &FileFix, bytes: &[u8]) -> std::io::Result<()> {
    match crate::source::decode_python_source(bytes) {
        crate::source::Source::Decoded(current) if current == fix.original => Ok(()),
        crate::source::Source::Decoded(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "refusing to overwrite {}: source changed after fixes were planned",
                fix.path.display()
            ),
        )),
        crate::source::Source::Undecodable(reason) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "refusing to overwrite {}: current source cannot be decoded: {reason}",
                fix.path.display()
            ),
        )),
    }
}

/// What a fix run produced: the files it would rewrite plus the number of
/// violations it detected but deliberately left untouched.
///
/// `declined` is every violation the checker would report (built-in *and*
/// `ty`-resolved) minus the ones rewritten: overloaded callees, synthesized
/// constructors, ambiguous `ty` displays, and call-site unpacking that makes
/// a rewrite unsafe. Surfacing it makes `fix` then `check` predictable — a
/// non-zero count is exactly what a subsequent `strict-kwargs` run (with the
/// same `--python`) will still report (issue #42).
#[derive(Debug, Clone)]
pub struct FixOutcome {
    /// Files the fixer would rewrite (empty when there is nothing to write).
    pub files: Vec<FileFix>,
    /// Violations detected but not rewritten.
    pub declined: usize,
    /// Violations detected but not rewritten, grouped by practical reason.
    pub declined_reasons: Vec<DeclinedFixReasonCount>,
}

/// Apply `insertions` to `source`, returning the rewritten text.
///
/// Copy each source span once, in offset order. Equal-offset insertions retain
/// the result of applying edits from highest to lowest offset: the last edit
/// at an offset appears first in the rewritten text.
pub fn apply_insertions(source: &str, insertions: &[Insertion]) -> String {
    let mut ordered: Vec<&Insertion> = insertions.iter().rev().collect();
    ordered.sort_by_key(|insertion| insertion.at);
    let extra: usize = insertions
        .iter()
        .map(|insertion| insertion.text.len())
        .sum();
    let mut out = String::with_capacity(source.len() + extra);
    let mut cursor = 0;
    for insertion in ordered {
        out.push_str(&source[cursor..insertion.at]);
        out.push_str(&insertion.text);
        cursor = insertion.at;
    }
    out.push_str(&source[cursor..]);
    out
}

fn git_diff_path(prefix: &str, path: &Path) -> String {
    let mut bytes = prefix.as_bytes().to_vec();
    bytes.extend_from_slice(path.as_os_str().as_encoded_bytes());
    if bytes
        .iter()
        .all(|byte| (b' '..=b'~').contains(byte) && !matches!(byte, b'"' | b'\\'))
    {
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    let mut quoted = String::from("\"");
    for byte in bytes {
        match byte {
            b'\n' => quoted.push_str("\\n"),
            b'\r' => quoted.push_str("\\r"),
            b'\t' => quoted.push_str("\\t"),
            b'\\' => quoted.push_str("\\\\"),
            b'"' => quoted.push_str("\\\""),
            b' '..=b'~' => quoted.push(char::from(byte)),
            _ => {
                let _ = write!(quoted, "\\{byte:03o}");
            }
        }
    }
    quoted.push('"');
    quoted
}

/// Render a unified diff between `original` and `fixed`.
///
/// The fixer never adds or removes newlines, so the two share a line count and
/// every change is an in-place line modification — that lets us pair lines by
/// index instead of running a full diff algorithm.
///
/// When `color` is `true`, removal lines are red, addition lines are green, and
/// hunk headers are bold — suitable for a terminal that supports ANSI codes.
/// Pass `false` when stdout is not a TTY or when `NO_COLOR` is set.
#[must_use]
#[cfg_attr(coverage, coverage(off))]
pub fn unified_diff(path: &Path, original: &str, fixed: &str, color: bool) -> String {
    const CONTEXT: usize = 3;

    // `str::split('\n')` yields a trailing empty segment for ordinary
    // newline-terminated files; that phantom line must not be counted or
    // emitted, or `git apply` rejects the hunk (#526).
    let before = split_physical_lines(original);
    let after = split_physical_lines(fixed);
    let line_count = before.len().min(after.len());
    let changed: Vec<usize> = (0..line_count).filter(|&i| before[i] != after[i]).collect();
    if changed.is_empty() {
        return String::new();
    }

    // Group changed lines into hunks, merging groups whose context windows
    // would touch or overlap.
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for &line in &changed {
        match groups.last_mut() {
            Some(last) if line <= last.1 + 2 * CONTEXT + 1 => last.1 = line,
            _ => groups.push((line, line)),
        }
    }

    let old_path = git_diff_path("a/", path);
    let new_path = git_diff_path("b/", path);
    let mut lines: Vec<String> = if color {
        vec![
            format!("{}", format!("--- {old_path}").bold()),
            format!("{}", format!("+++ {new_path}").bold()),
        ]
    } else {
        vec![format!("--- {old_path}"), format!("+++ {new_path}")]
    };
    for (first, last) in groups {
        let start = first.saturating_sub(CONTEXT);
        let end = (last + CONTEXT).min(line_count - 1);
        let len = end - start + 1;
        let hunk = format!("@@ -{0},{len} +{0},{len} @@", start + 1);
        lines.push(if color {
            format!("{}", hunk.bold())
        } else {
            hunk
        });
        for i in start..=end {
            if before[i] == after[i] {
                lines.push(format!(" {}", before[i]));
                if i + 1 == before.len() && !original.ends_with('\n') {
                    lines.push("\\ No newline at end of file".to_string());
                }
            } else {
                let removal = format!("-{}", before[i]);
                let addition = format!("+{}", after[i]);
                lines.push(if color {
                    format!("{}", removal.red())
                } else {
                    removal
                });
                if i + 1 == before.len() && !original.ends_with('\n') {
                    lines.push("\\ No newline at end of file".to_string());
                }
                lines.push(if color {
                    format!("{}", addition.green())
                } else {
                    addition
                });
                if i + 1 == after.len() && !fixed.ends_with('\n') {
                    lines.push("\\ No newline at end of file".to_string());
                }
            }
        }
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// Split into physical lines without the empty segment `split('\n')` adds
/// after a trailing newline.
#[cfg_attr(coverage, coverage(off))]
fn split_physical_lines(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    lines
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    /// Build a crashed transaction: `a.py` holds `destination_text`, the
    /// backup holds `backup_text`, and the journal is uncommitted.
    fn stage_crashed_journal(
        directory: &Path,
        destination_text: &str,
        backup_text: &str,
        recorded_text: &str,
    ) -> PathBuf {
        let destination = directory.join("a.py");
        let backup = directory.join(".strict-kwargs-fix-999-0.old");
        std::fs::write(&destination, destination_text).expect("write destination");
        std::fs::write(&backup, backup_text).expect("write backup");
        let journal = FixJournal {
            committed: false,
            entries: vec![JournalEntry {
                destination,
                staged: directory.join(".strict-kwargs-fix-999-0.new"),
                backup,
                fixed_digest: content_digest(recorded_text.as_bytes()),
            }],
        };
        let path = directory.join(format!("{FIX_JOURNAL_PREFIX}999.json"));
        write_journal(&path, &journal).expect("write journal");
        path
    }

    /// A journal that outlived its crash must not discard content the file has
    /// gained since (issue #1117).
    #[test]
    fn recovery_leaves_a_destination_the_transaction_did_not_write() {
        let directory = tempfile::tempdir().expect("tempdir");
        let journal = stage_crashed_journal(
            directory.path(),
            "EDITED_LATER = 1\n",
            "ORIGINAL = 1\n",
            "WHAT_THE_FIX_WROTE = 1\n",
        );
        recover_journal(&journal).expect("recover");
        assert_eq!(
            std::fs::read_to_string(directory.path().join("a.py")).expect("read destination"),
            "EDITED_LATER = 1\n"
        );
        assert!(!journal.exists(), "the journal must be cleaned up");
        assert!(
            !directory
                .path()
                .join(".strict-kwargs-fix-999-0.old")
                .exists(),
            "the superseded backup must be dropped"
        );
    }

    /// A destination still holding exactly what the transaction wrote is rolled
    /// back (issue #1117).
    #[test]
    fn recovery_restores_a_destination_the_transaction_wrote() {
        let directory = tempfile::tempdir().expect("tempdir");
        let journal = stage_crashed_journal(
            directory.path(),
            "WHAT_THE_FIX_WROTE = 1\n",
            "ORIGINAL = 1\n",
            "WHAT_THE_FIX_WROTE = 1\n",
        );
        recover_journal(&journal).expect("recover");
        assert_eq!(
            std::fs::read_to_string(directory.path().join("a.py")).expect("read destination"),
            "ORIGINAL = 1\n"
        );
        assert!(!journal.exists(), "the journal must be cleaned up");
    }

    /// A crash between the two renames leaves no destination, so the backup is
    /// the only copy and must be restored (issue #1117).
    #[test]
    fn recovery_restores_a_missing_destination_from_its_backup() {
        let directory = tempfile::tempdir().expect("tempdir");
        let journal = stage_crashed_journal(
            directory.path(),
            "PLACEHOLDER = 1\n",
            "ORIGINAL = 1\n",
            "WHAT_THE_FIX_WROTE = 1\n",
        );
        std::fs::remove_file(directory.path().join("a.py")).expect("remove destination");
        recover_journal(&journal).expect("recover");
        assert_eq!(
            std::fs::read_to_string(directory.path().join("a.py")).expect("read destination"),
            "ORIGINAL = 1\n"
        );
    }

    /// A journal written before `fixed_digest` existed digests to zero, which
    /// matches nothing, so it is cleaned up rather than applied (issue #1117).
    #[test]
    fn recovery_declines_a_journal_without_a_recorded_digest() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("a.py");
        let backup = directory.path().join(".strict-kwargs-fix-999-0.old");
        std::fs::write(&destination, "EDITED_LATER = 1\n").expect("write destination");
        std::fs::write(&backup, "ORIGINAL = 1\n").expect("write backup");
        let journal_path = directory
            .path()
            .join(format!("{FIX_JOURNAL_PREFIX}999.json"));
        std::fs::write(
            &journal_path,
            serde_json::to_vec(&serde_json::json!({
                "committed": false,
                "entries": [{
                    "destination": destination,
                    "staged": directory.path().join(".strict-kwargs-fix-999-0.new"),
                    "backup": backup,
                }],
            }))
            .expect("serialize legacy journal"),
        )
        .expect("write legacy journal");
        recover_journal(&journal_path).expect("recover");
        assert_eq!(
            std::fs::read_to_string(&destination).expect("read destination"),
            "EDITED_LATER = 1\n"
        );
    }

    #[test]
    fn apply_insertions_splices_high_to_low() {
        let out = apply_insertions(
            "f(a, b)",
            &[
                Insertion {
                    at: 2,
                    text: "x=".to_string(),
                },
                Insertion {
                    at: 5,
                    text: "y=".to_string(),
                },
            ],
        );
        assert_eq!(out, "f(x=a, y=b)");
    }

    #[test]
    fn apply_insertions_preserves_equal_offset_order_and_unicode() {
        let edits = [
            Insertion {
                at: 4,
                text: "end".into(),
            },
            Insertion {
                at: 0,
                text: "first".into(),
            },
            Insertion {
                at: 2,
                text: "left".into(),
            },
            Insertion {
                at: 2,
                text: "right".into(),
            },
        ];
        assert_eq!(apply_insertions("éø", &edits), "firstérightleftøend");
        assert_eq!(apply_insertions("", &[]), "");
    }

    #[test]
    fn write_preserving_encoding_rejects_unrepresentable_text() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("legacy.py");
        std::fs::write(&path, b"# coding: ascii\nx = 1\n").expect("write source");
        let fix = FileFix {
            path,
            original: "# coding: ascii\nx = 1\n".to_owned(),
            fixed: "# coding: ascii\nx = '\u{e9}'\n".to_owned(),
            count: 1,
        };

        let error = fix
            .write_preserving_encoding()
            .expect_err("ascii cannot represent the rewritten text");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn write_preserving_encoding_updates_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("source.py");
        std::fs::write(&path, "before\n").expect("write source");
        let fix = FileFix {
            path: path.clone(),
            original: "before\n".to_owned(),
            fixed: "after\n".to_owned(),
            count: 1,
        };

        fix.write_preserving_encoding().expect("write fix");
        assert_eq!(
            std::fs::read_to_string(path).expect("read source"),
            "after\n"
        );
    }

    #[test]
    fn write_preserving_encoding_rejects_a_stale_fix() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("source.py");
        std::fs::write(&path, "edited independently\n").expect("write source");
        let fix = FileFix {
            path: path.clone(),
            original: "analyzed source\n".to_owned(),
            fixed: "fixed analyzed source\n".to_owned(),
            count: 1,
        };

        let error = fix
            .write_preserving_encoding()
            .expect_err("stale fix must be rejected");

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error
            .to_string()
            .contains("changed after fixes were planned"));
        assert_eq!(
            std::fs::read_to_string(path).expect("read source"),
            "edited independently\n"
        );
    }

    #[test]
    fn write_all_preflights_every_file_before_changing_any() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = dir.path().join("first.py");
        let invalid_target = dir.path().join("directory");
        std::fs::write(&first, "before\n").expect("write first");
        std::fs::create_dir(&invalid_target).expect("mkdir");
        let fixes = vec![
            FileFix {
                path: first.clone(),
                original: "before\n".to_owned(),
                fixed: "after\n".to_owned(),
                count: 1,
            },
            FileFix {
                path: invalid_target,
                original: String::new(),
                fixed: String::new(),
                count: 1,
            },
        ];

        assert!(write_all_preserving_encoding(&fixes).is_err());
        assert_eq!(
            std::fs::read_to_string(first).expect("read first"),
            "before\n"
        );
    }

    #[test]
    fn write_all_rejects_unrepresentable_text_before_writing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("legacy.py");
        std::fs::write(&path, b"# coding: ascii\nx = 1\n").expect("write source");
        let fixes = [FileFix {
            path: path.clone(),
            original: "# coding: ascii\nx = 1\n".to_owned(),
            fixed: "# coding: ascii\nx = '\u{e9}'\n".to_owned(),
            count: 1,
        }];

        let error = write_all_preserving_encoding(&fixes)
            .expect_err("ascii cannot represent the rewritten text");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(
            std::fs::read(path).expect("read source"),
            b"# coding: ascii\nx = 1\n"
        );
    }

    #[test]
    fn write_all_rejects_a_stale_fix_before_writing_any_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = dir.path().join("first.py");
        let stale = dir.path().join("stale.py");
        std::fs::write(&first, "first before\n").expect("write first");
        std::fs::write(&stale, "independent edit\n").expect("write stale");
        let fixes = [
            FileFix {
                path: first.clone(),
                original: "first before\n".to_owned(),
                fixed: "first after\n".to_owned(),
                count: 1,
            },
            FileFix {
                path: stale.clone(),
                original: "stale before\n".to_owned(),
                fixed: "stale after\n".to_owned(),
                count: 1,
            },
        ];

        let error = write_all_preserving_encoding(&fixes)
            .expect_err("stale fix must fail during preflight");

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(
            std::fs::read_to_string(first).expect("read first"),
            "first before\n"
        );
        assert_eq!(
            std::fs::read_to_string(stale).expect("read stale"),
            "independent edit\n"
        );
    }

    #[test]
    fn recovery_rolls_back_an_interrupted_transaction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let destination = dir.path().join("source.py");
        let staged = dir.path().join("source.new");
        let backup = dir.path().join("source.old");
        let journal_path = dir.path().join(".strict-kwargs-fix-journal-test.json");
        std::fs::write(&destination, "fixed\n").expect("write partial replacement");
        std::fs::write(&backup, "before\n").expect("write backup");
        let journal = FixJournal {
            committed: false,
            entries: vec![JournalEntry {
                destination: destination.clone(),
                staged,
                backup: backup.clone(),
                fixed_digest: content_digest(b"fixed\n"),
            }],
        };
        write_journal(&journal_path, &journal).expect("write journal");

        recover_journal(&journal_path).expect("recover transaction");

        assert_eq!(
            std::fs::read_to_string(destination).expect("read destination"),
            "before\n"
        );
        assert!(!backup.exists());
        assert!(!journal_path.exists());
    }

    #[test]
    fn write_all_updates_every_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = dir.path().join("first.py");
        let second = dir.path().join("second.py");
        std::fs::write(&first, "first before\n").expect("write first");
        std::fs::write(&second, "second before\n").expect("write second");
        let fixes = vec![
            FileFix {
                path: first.clone(),
                original: "first before\n".to_owned(),
                fixed: "first after\n".to_owned(),
                count: 1,
            },
            FileFix {
                path: second.clone(),
                original: "second before\n".to_owned(),
                fixed: "second after\n".to_owned(),
                count: 1,
            },
        ];

        write_all_preserving_encoding(&fixes).expect("write every fix");
        assert_eq!(
            std::fs::read_to_string(first).expect("read first"),
            "first after\n"
        );
        assert_eq!(
            std::fs::read_to_string(second).expect("read second"),
            "second after\n"
        );
    }

    #[test]
    fn declined_fix_reason_counts_are_ordered_and_labeled() {
        assert_eq!(
            DeclinedFixReason::DefinitionParameterKinds.label(),
            "parameter kinds require a signature edit"
        );
        assert_eq!(
            DeclinedFixReason::DataclassFieldKinds.label(),
            "dataclass field kinds require a class edit"
        );
        let reasons = [
            DeclinedFixReason::UnsupportedSignatureShape,
            DeclinedFixReason::UnresolvedOverload,
            DeclinedFixReason::UnsafeCallSiteUnpacking,
            DeclinedFixReason::UnresolvedOverload,
            DeclinedFixReason::TyDefinitionOnly,
            DeclinedFixReason::AmbiguousTyHover,
            DeclinedFixReason::SynthesizedConstructor,
        ];

        assert_eq!(
            declined_fix_reason_counts(&reasons),
            vec![
                DeclinedFixReasonCount {
                    reason: DeclinedFixReason::SynthesizedConstructor,
                    count: 1,
                },
                DeclinedFixReasonCount {
                    reason: DeclinedFixReason::UnresolvedOverload,
                    count: 2,
                },
                DeclinedFixReasonCount {
                    reason: DeclinedFixReason::AmbiguousTyHover,
                    count: 1,
                },
                DeclinedFixReasonCount {
                    reason: DeclinedFixReason::TyDefinitionOnly,
                    count: 1,
                },
                DeclinedFixReasonCount {
                    reason: DeclinedFixReason::UnsafeCallSiteUnpacking,
                    count: 1,
                },
                DeclinedFixReasonCount {
                    reason: DeclinedFixReason::UnsupportedSignatureShape,
                    count: 1,
                },
            ]
        );
        assert_eq!(
            reasons.map(DeclinedFixReason::label),
            [
                "unsupported signature shape",
                "unresolved overload",
                "unsafe call-site unpacking",
                "unresolved overload",
                "ty/goto-definition-only resolution",
                "ambiguous ty hover",
                "synthesized constructor",
            ]
        );
    }

    #[test]
    fn unified_diff_empty_when_unchanged() {
        let path = Path::new("m.py");
        assert_eq!(unified_diff(path, "a\nb\n", "a\nb\n", false), "");
    }

    #[test]
    fn unified_diff_single_hunk_with_context_clamped() {
        let original = "l1\nl2\nf(a)\nl4\nl5\n";
        let fixed = "l1\nl2\nf(x=a)\nl4\nl5\n";
        let diff = unified_diff(Path::new("pkg/m.py"), original, fixed, false);
        assert_eq!(
            diff,
            "--- a/pkg/m.py\n\
             +++ b/pkg/m.py\n\
             @@ -1,5 +1,5 @@\n\
             \u{20}l1\n\
             \u{20}l2\n\
             -f(a)\n\
             +f(x=a)\n\
             \u{20}l4\n\
             \u{20}l5\n"
        );
        // Context window clamps at the start (`saturating_sub`) and end
        // (`min(line_count - 1)`).
        assert!(diff.starts_with("--- a/pkg/m.py\n+++ b/pkg/m.py\n@@ -1,5"));
    }

    #[test]
    fn unified_diff_newline_terminated_file_applies_with_git() {
        // Issue #526: trailing-newline files must not emit a phantom blank
        // context line that makes `git apply` reject the patch.
        let original = "def target(value: int) -> None: ...\ntarget(1)\n";
        let fixed = "def target(value: int) -> None: ...\ntarget(value=1)\n";
        let diff = unified_diff(Path::new("main.py"), original, fixed, false);
        assert!(
            diff.contains("@@ -1,2 +1,2 @@\n"),
            "unexpected hunk header in: {diff}"
        );
        assert!(
            !diff.ends_with(" \n\n") && !diff.contains("\n \n"),
            "phantom blank context line in: {diff:?}"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("main.py");
        std::fs::write(&path, original).expect("write");
        let patch_path = dir.path().join("fix.patch");
        std::fs::write(&patch_path, &diff).expect("write patch");
        let status = std::process::Command::new("git")
            .args(["apply", "--check", "--unsafe-paths"])
            .arg(&patch_path)
            .current_dir(dir.path())
            .status()
            .expect("git apply");
        assert!(status.success(), "git apply --check failed for: {diff}");
    }

    #[test]
    fn unified_diff_marks_missing_final_newline_on_both_sides() {
        let diff = unified_diff(Path::new("m.py"), "f(1)", "f(value=1)", false);
        assert!(diff.contains(
            "-f(1)\n\\ No newline at end of file\n+f(value=1)\n\\ No newline at end of file\n"
        ));
        assert_eq!(diff.matches("\\ No newline at end of file").count(), 2);
    }

    #[test]
    fn unified_diff_merges_near_changes_into_one_hunk() {
        // Two changed lines 4 apart: within `2*CONTEXT+1`, so one hunk.
        let original = "c0\nc1\nA\nc3\nc4\nB\nc6\nc7\n";
        let fixed = "c0\nc1\nA1\nc3\nc4\nB1\nc6\nc7\n";
        let diff = unified_diff(Path::new("m.py"), original, fixed, false);
        assert_eq!(diff.matches("@@").count(), 2); // one hunk header (`@@ ... @@`)
        assert!(diff.contains("-A\n+A1\n"));
        assert!(diff.contains("-B\n+B1\n"));
    }

    #[test]
    fn unified_diff_quotes_unsafe_path_bytes() {
        for (path, escaped) in [
            ("line\nbreak.py", "line\\nbreak.py"),
            ("tab\tname.py", "tab\\tname.py"),
            ("back\\slash.py", "back\\\\slash.py"),
            ("\"quote.py", "\\\"quote.py"),
        ] {
            let diff = unified_diff(Path::new(path), "f(1)\n", "f(x=1)\n", false);
            let expected_old = format!("--- \"a/{escaped}\"");
            let expected_new = format!("+++ \"b/{escaped}\"");
            let mut lines = diff.lines();
            assert_eq!(lines.next(), Some(expected_old.as_str()));
            assert_eq!(lines.next(), Some(expected_new.as_str()));
        }
    }

    #[test]
    fn unified_diff_color_contains_ansi_codes() {
        let original = "f(a)\n";
        let fixed = "f(x=a)\n";
        let diff = unified_diff(Path::new("m.py"), original, fixed, true);
        // ANSI escape sequences are present in colored output.
        assert!(
            diff.contains("\x1b["),
            "expected ANSI codes in colored diff"
        );
        // Structural markers still present (possibly wrapped in color codes).
        assert!(diff.contains("---"));
        assert!(diff.contains("+++"));
        assert!(diff.contains("@@"));
        assert!(diff.contains("f(a)"));
        assert!(diff.contains("f(x=a)"));
    }

    #[test]
    fn unified_diff_splits_distant_changes_into_two_hunks() {
        let mut before = String::from("X\n");
        for _ in 0..20 {
            before.push_str("ctx\n");
        }
        before.push_str("Y\n");
        let after = before.replace("X\n", "X1\n").replace("Y\n", "Y1\n");
        let diff = unified_diff(Path::new("m.py"), &before, &after, false);
        // Two separate hunks => two `@@ ... @@` headers.
        assert_eq!(diff.matches("@@ -").count(), 2);
        assert!(diff.contains("-X\n+X1\n"));
        assert!(diff.contains("-Y\n+Y1\n"));
    }
}

/// Exercises `unified_diff` newline branches under llvm-cov. The main `tests`
/// module is `#[coverage(off)]`.
#[cfg(test)]
mod unified_diff_coverage {
    use super::unified_diff;
    use std::path::Path;

    #[test]
    fn unified_diff_colored_missing_final_newline_on_both_sides() {
        let diff = unified_diff(Path::new("m.py"), "f(1)", "f(value=1)", true);
        assert!(diff.contains("\x1b["));
        assert_eq!(diff.matches("\\ No newline at end of file").count(), 2);
    }

    #[test]
    fn unified_diff_colored_missing_newline_on_unchanged_context_line() {
        let diff = unified_diff(
            Path::new("m.py"),
            "def f(a: int) -> None: ...\nf(1)\n# unchanged",
            "def f(a: int) -> None: ...\nf(value=1)\n# unchanged",
            true,
        );
        assert!(diff.contains("\x1b["));
        assert!(
            diff.contains(" # unchanged\n\\ No newline at end of file\n"),
            "diff: {diff}"
        );
    }
}

/// Exercises `git_diff_path` under llvm-cov. The main `tests` module is
/// `#[coverage(off)]`.
#[cfg(test)]
mod git_diff_path_coverage {
    use super::{git_diff_path, unified_diff};
    use std::path::Path;

    #[test]
    fn git_diff_path_keeps_safe_paths_unquoted() {
        assert_eq!(
            git_diff_path("a/", Path::new("pkg/main.py")),
            "a/pkg/main.py"
        );
    }

    #[test]
    fn git_diff_path_quotes_control_bytes_with_octal_escapes() {
        assert_eq!(
            git_diff_path("a/", Path::new("ctrl\x01name.py")),
            "\"a/ctrl\\001name.py\""
        );
    }

    #[test]
    fn git_diff_path_quotes_carriage_return() {
        let diff = unified_diff(Path::new("line\rname.py"), "f(1)\n", "f(x=1)\n", false);
        assert!(diff.starts_with("--- \"a/line\\rname.py\"\n"));
    }
}

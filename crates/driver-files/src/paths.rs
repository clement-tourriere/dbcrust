//! Which local files a `file_path` names.
//!
//! [`plan_path`] decides, without reading directories, what a path or glob
//! means (an existing file, an existing directory, or a pattern over a fixed
//! directory), and [`expand_glob`] walks the filesystem for the pattern case.
//! Nothing here hands a wildcard-bearing string to DataFusion: the files that
//! match are listed here and passed on one by one as `file:` URLs.

use dbcrust_core::database::DatabaseError;
use glob::{MatchOptions, Pattern};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

/// The file family a client reads, which decides what a glob may match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileFamily {
    Csv,
    Parquet,
    Json,
}

impl FileFamily {
    /// Lower-case suffixes (with the dot) of the logical file name, that is
    /// the name without a compression suffix.
    fn suffixes(self) -> &'static [&'static str] {
        match self {
            FileFamily::Csv => &[".csv", ".tsv", ".tab"],
            FileFamily::Parquet => &[".parquet", ".parq"],
            FileFamily::Json => &[".json", ".jsonl", ".ndjson", ".json-lines"],
        }
    }

    /// Human name for messages.
    pub(crate) fn label(self) -> &'static str {
        match self {
            FileFamily::Csv => "CSV",
            FileFamily::Parquet => "Parquet",
            FileFamily::Json => "JSON",
        }
    }
}

/// Outer compression named by a file's last suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Compression {
    None,
    /// `.gz` / `.gzip`: decompressed into a temporary file before reading.
    Gzip,
    /// `.bz2` / `.xz` / `.zst`: recognised, but not readable.
    Unsupported(&'static str),
}

/// A file name split into its logical name (lower case, without compression
/// suffix) and the compression that was stripped.
pub(crate) fn split_compression(file_name: &str) -> (String, Compression) {
    let lower = file_name.to_ascii_lowercase();
    for (suffix, compression) in [
        (".gz", Compression::Gzip),
        (".gzip", Compression::Gzip),
        (".bz2", Compression::Unsupported(".bz2")),
        (".xz", Compression::Unsupported(".xz")),
        (".zst", Compression::Unsupported(".zst")),
    ] {
        if let Some(stripped) = lower.strip_suffix(suffix) {
            return (stripped.to_string(), compression);
        }
    }
    (lower, Compression::None)
}

/// Whether `file_name` is a file `family` reads (case-insensitive suffix,
/// after stripping a compression suffix); returns the compression if so.
pub(crate) fn eligible(file_name: &str, family: FileFamily) -> Option<Compression> {
    let (logical, compression) = split_compression(file_name);
    family
        .suffixes()
        .iter()
        .any(|suffix| logical.ends_with(suffix))
        .then_some(compression)
}

/// One component of the part of a glob that follows its fixed directory.
#[derive(Debug, Clone)]
pub(crate) enum Segment {
    /// A plain name.
    Literal(OsString),
    /// A component with `*`, `?` or `[…]`.
    Pattern(Pattern),
    /// `**`: zero or more directories (as the last component, every file below).
    Recursive,
}

/// A pattern over the files below one fixed directory.
#[derive(Debug, Clone)]
pub(crate) struct GlobPlan {
    /// Directory the walk starts in (symlinks resolved when it exists).
    pub root: PathBuf,
    pub segments: Vec<Segment>,
}

/// What a `file_path` means.
#[derive(Debug, Clone)]
pub(crate) enum PathPlan {
    /// An existing file.
    File(PathBuf),
    /// An existing directory (registered as a listing table, as before).
    Directory(PathBuf),
    /// A pattern; its files are found by [`expand_glob`].
    Glob(GlobPlan),
}

/// A planned path with the names the client shows for it.
#[derive(Debug, Clone)]
pub(crate) struct PlannedPath {
    pub plan: PathPlan,
    /// The absolute path or pattern as the user spelled it (relative to the
    /// working directory, `.`/`..` folded, symlinks not resolved).
    pub resolved: String,
    /// Directory (or file) name the table is named after, before sanitising.
    pub name_source: NameSource,
}

/// Where a table name comes from.
#[derive(Debug, Clone)]
pub(crate) enum NameSource {
    /// A file or directory: its own name (file stem) is used.
    Path(PathBuf),
    /// A glob: the last component of its fixed directory, if any.
    FixedDirectory(Option<String>),
}

const MATCH_OPTIONS: MatchOptions = MatchOptions {
    case_sensitive: true,
    require_literal_separator: true,
    require_literal_leading_dot: true,
};

fn has_wildcard(text: &str) -> bool {
    text.contains(['*', '?', '['])
}

fn path_error(message: String) -> DatabaseError {
    DatabaseError::ConnectionError(message)
}

/// Decide what `raw` (relative to `cwd`) means. `exists` answers whether a
/// path exists on disk, so an existing file or directory whose name contains
/// `[`, `?` or `*` is taken literally before any pattern reading.
pub(crate) fn plan_path(
    raw: &str,
    cwd: &Path,
    exists: &dyn Fn(&Path) -> bool,
) -> Result<PlannedPath, DatabaseError> {
    let absolute = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        cwd.join(raw)
    };
    let lexical = fold_dots(&absolute);
    let resolved = lexical.to_string_lossy().into_owned();

    // An existing file or directory always wins over a pattern reading.
    if exists(&absolute) {
        let plan = if absolute.is_dir() {
            PathPlan::Directory(absolute.clone())
        } else {
            PathPlan::File(absolute.clone())
        };
        return Ok(PlannedPath {
            plan,
            resolved,
            name_source: NameSource::Path(lexical),
        });
    }

    if !has_wildcard(raw) {
        return Err(path_error(format!("File not found: {resolved}")));
    }

    // Walk the components: a leading run without wildcards (or whose
    // wildcard-looking name exists on disk) is the fixed directory; the rest
    // is the pattern.
    let mut fixed = PathBuf::new();
    let mut lexical_fixed = PathBuf::new();
    let mut segments: Vec<Segment> = Vec::new();
    for component in absolute.components() {
        match component {
            Component::Normal(name) if segments.is_empty() => {
                let text = name.to_string_lossy();
                let candidate = fixed.join(name);
                if has_wildcard(&text) && !exists(&candidate) {
                    segments.push(segment(name)?);
                } else {
                    fixed = candidate;
                    lexical_fixed.push(name);
                }
            }
            Component::Normal(name) => segments.push(segment(name)?),
            Component::CurDir => {}
            Component::ParentDir if segments.is_empty() => {
                fixed.push("..");
                lexical_fixed.pop();
            }
            Component::ParentDir => {
                return Err(path_error(format!(
                    "'..' cannot follow a wildcard in '{resolved}'"
                )));
            }
            other => {
                fixed.push(other.as_os_str());
                lexical_fixed.push(other.as_os_str());
            }
        }
    }

    if segments.is_empty() {
        return Err(path_error(format!("File not found: {resolved}")));
    }

    let name = lexical_fixed
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    let root = std::fs::canonicalize(&fixed).unwrap_or(fixed);
    Ok(PlannedPath {
        plan: PathPlan::Glob(GlobPlan { root, segments }),
        resolved,
        name_source: NameSource::FixedDirectory(name),
    })
}

fn segment(name: &std::ffi::OsStr) -> Result<Segment, DatabaseError> {
    let text = name.to_string_lossy();
    if text == "**" {
        return Ok(Segment::Recursive);
    }
    if has_wildcard(&text) {
        return Pattern::new(&text)
            .map(Segment::Pattern)
            .map_err(|e| path_error(format!("Invalid glob pattern component '{text}': {e}")));
    }
    Ok(Segment::Literal(name.to_os_string()))
}

/// `.` and `..` folded away lexically (for naming and display only).
fn fold_dots(path: &Path) -> PathBuf {
    let mut folded = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                folded.pop();
            }
            other => folded.push(other.as_os_str()),
        }
    }
    folded
}

fn read_dir_error(dir: &Path, error: &std::io::Error) -> DatabaseError {
    path_error(format!(
        "Failed to read directory '{}': {error}",
        dir.display()
    ))
}

/// Every regular file the pattern matches, sorted and without duplicates
/// (by real path: a symlink to another match is not listed again).
/// Directories are skipped, and `**` never descends into a directory symlink
/// (so a link back to an ancestor cannot loop). Any directory that cannot be
/// read is an error naming it.
pub(crate) fn expand_glob(plan: &GlobPlan) -> Result<Vec<PathBuf>, DatabaseError> {
    let mut found = BTreeSet::new();
    walk(&plan.root, &plan.segments, &mut found)?;
    // A file reached by its own name and through a symlink is one file: keep
    // the first name (in sorted order) of every real path.
    let mut real_paths = BTreeSet::new();
    Ok(found
        .into_iter()
        .filter(|path| real_paths.insert(std::fs::canonicalize(path).unwrap_or(path.clone())))
        .collect())
}

fn is_hidden(name: &str) -> bool {
    name.starts_with('.')
}

fn walk(
    dir: &Path,
    segments: &[Segment],
    found: &mut BTreeSet<PathBuf>,
) -> Result<(), DatabaseError> {
    let Some((first, rest)) = segments.split_first() else {
        return Ok(());
    };
    match first {
        Segment::Literal(name) => {
            let path = dir.join(name);
            descend(&path, rest, found)?;
        }
        Segment::Pattern(pattern) => {
            for entry in std::fs::read_dir(dir).map_err(|e| read_dir_error(dir, &e))? {
                let entry = entry.map_err(|e| read_dir_error(dir, &e))?;
                let name = entry.file_name();
                if pattern.matches_with(&name.to_string_lossy(), MATCH_OPTIONS) {
                    descend(&entry.path(), rest, found)?;
                }
            }
        }
        Segment::Recursive if rest.is_empty() => collect_below(dir, found)?,
        Segment::Recursive => {
            // Zero directories, then every real (non-link, non-hidden) subdirectory
            walk(dir, rest, found)?;
            for entry in std::fs::read_dir(dir).map_err(|e| read_dir_error(dir, &e))? {
                let entry = entry.map_err(|e| read_dir_error(dir, &e))?;
                let file_type = entry
                    .file_type()
                    .map_err(|e| read_dir_error(&entry.path(), &e))?;
                if file_type.is_dir() && !is_hidden(&entry.file_name().to_string_lossy()) {
                    walk(&entry.path(), segments, found)?;
                }
            }
        }
    }
    Ok(())
}

/// A match of one segment: a file ends the pattern, a directory continues it.
fn descend(
    path: &Path,
    rest: &[Segment],
    found: &mut BTreeSet<PathBuf>,
) -> Result<(), DatabaseError> {
    // `metadata` follows links; a dangling link simply is not a file
    let Ok(metadata) = std::fs::metadata(path) else {
        return Ok(());
    };
    if rest.is_empty() {
        if metadata.is_file() {
            found.insert(path.to_path_buf());
        }
    } else if metadata.is_dir() {
        walk(path, rest, found)?;
    }
    Ok(())
}

/// Every regular file below `dir`, not following directory links and not
/// entering hidden directories (the trailing `**`).
fn collect_below(dir: &Path, found: &mut BTreeSet<PathBuf>) -> Result<(), DatabaseError> {
    for entry in std::fs::read_dir(dir).map_err(|e| read_dir_error(dir, &e))? {
        let entry = entry.map_err(|e| read_dir_error(dir, &e))?;
        let name = entry.file_name();
        if is_hidden(&name.to_string_lossy()) {
            continue;
        }
        let path = entry.path();
        let file_type = entry.file_type().map_err(|e| read_dir_error(&path, &e))?;
        if file_type.is_dir() {
            collect_below(&path, found)?;
        } else if std::fs::metadata(&path).is_ok_and(|m| m.is_file()) {
            found.insert(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn real_exists(path: &Path) -> bool {
        path.exists()
    }

    fn touch(root: &Path, relative: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    }

    fn names(root: &Path, paths: &[PathBuf]) -> Vec<String> {
        paths
            .iter()
            .map(|p| {
                p.strip_prefix(std::fs::canonicalize(root).unwrap())
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    fn glob(root: &Path, pattern: &str) -> Vec<String> {
        let planned = plan_path(pattern, root, &real_exists).unwrap();
        let PathPlan::Glob(plan) = planned.plan else {
            panic!("not a glob: {pattern}");
        };
        names(root, &expand_glob(&plan).unwrap())
    }

    #[rstest]
    #[case("a.csv", FileFamily::Csv, Some(Compression::None))]
    #[case("A.CSV", FileFamily::Csv, Some(Compression::None))]
    #[case("a.tsv", FileFamily::Csv, Some(Compression::None))]
    #[case("a.tab", FileFamily::Csv, Some(Compression::None))]
    #[case("a.csv.gz", FileFamily::Csv, Some(Compression::Gzip))]
    #[case("a.csv.GZIP", FileFamily::Csv, Some(Compression::Gzip))]
    #[case("a.csv.zst", FileFamily::Csv, Some(Compression::Unsupported(".zst")))]
    #[case("a.csv.bz2", FileFamily::Csv, Some(Compression::Unsupported(".bz2")))]
    #[case("a.csv.xz", FileFamily::Csv, Some(Compression::Unsupported(".xz")))]
    #[case("a.parq", FileFamily::Parquet, Some(Compression::None))]
    #[case("a.PARQUET", FileFamily::Parquet, Some(Compression::None))]
    #[case("a.parquet.gz", FileFamily::Parquet, Some(Compression::Gzip))]
    #[case("a.jsonl", FileFamily::Json, Some(Compression::None))]
    #[case("a.ndjson", FileFamily::Json, Some(Compression::None))]
    #[case("a.json-lines", FileFamily::Json, Some(Compression::None))]
    #[case("a.json", FileFamily::Csv, None)]
    #[case("a.csv", FileFamily::Parquet, None)]
    #[case("a.txt", FileFamily::Csv, None)]
    #[case("gz", FileFamily::Csv, None)]
    fn eligibility_is_by_logical_suffix(
        #[case] name: &str,
        #[case] family: FileFamily,
        #[case] expected: Option<Compression>,
    ) {
        assert_eq!(eligible(name, family), expected);
    }

    #[test]
    fn star_stays_in_one_component_and_skips_directories() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "logs/app-1.csv");
        touch(dir.path(), "logs/app-2.csv");
        touch(dir.path(), "logs/other.csv");
        touch(dir.path(), "logs/sub/app-3.csv");
        std::fs::create_dir(dir.path().join("logs/app-dir.csv")).unwrap();
        assert_eq!(
            glob(dir.path(), "logs/app-*.csv"),
            vec!["logs/app-1.csv", "logs/app-2.csv"]
        );
    }

    #[test]
    fn question_mark_and_classes() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["f1.csv", "f2.csv", "f3.csv", "f10.csv", "g1.csv"] {
            touch(dir.path(), name);
        }
        assert_eq!(
            glob(dir.path(), "f?.csv"),
            vec!["f1.csv", "f2.csv", "f3.csv"]
        );
        assert_eq!(glob(dir.path(), "f[12].csv"), vec!["f1.csv", "f2.csv"]);
        assert_eq!(glob(dir.path(), "f[!12].csv"), vec!["f3.csv"]);
    }

    #[test]
    fn double_star_matches_zero_or_more_directories() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "logs/a.csv");
        touch(dir.path(), "logs/x/b.csv");
        touch(dir.path(), "logs/x/y/c.csv");
        touch(dir.path(), "logs/x/y/c.txt");
        touch(dir.path(), "logs/.hidden/d.csv");
        assert_eq!(
            glob(dir.path(), "logs/**/*.csv"),
            vec!["logs/a.csv", "logs/x/b.csv", "logs/x/y/c.csv"]
        );
        // Also with the pattern at the root of the fixed directory
        assert_eq!(
            glob(&dir.path().join("logs"), "**/c.csv"),
            vec!["x/y/c.csv"]
        );
    }

    #[test]
    fn trailing_double_star_means_every_file_below() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "d/a.csv");
        touch(dir.path(), "d/x/b.csv");
        assert_eq!(glob(dir.path(), "d/**"), vec!["d/a.csv", "d/x/b.csv"]);
    }

    #[test]
    fn hidden_files_need_a_literal_dot() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "a.csv");
        touch(dir.path(), ".b.csv");
        assert_eq!(glob(dir.path(), "*.csv"), vec!["a.csv"]);
        assert_eq!(glob(dir.path(), ".*.csv"), vec![".b.csv"]);
    }

    #[test]
    fn matching_is_case_sensitive_but_eligibility_is_not() {
        let dir = tempfile::tempdir().unwrap();
        // Names that differ by more than case: macOS and Windows disks would
        // make `A.csv` and `a.csv` one file
        touch(dir.path(), "Aone.csv");
        touch(dir.path(), "atwo.csv");
        touch(dir.path(), "athree.CSV");
        assert_eq!(glob(dir.path(), "a*"), vec!["athree.CSV", "atwo.csv"]);
    }

    #[cfg(unix)]
    #[test]
    fn double_star_does_not_follow_directory_links() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "d/a.csv");
        // A link back to an ancestor would loop forever if followed
        std::os::unix::fs::symlink(dir.path(), dir.path().join("d/loop")).unwrap();
        assert_eq!(glob(dir.path(), "d/**/*.csv"), vec!["d/a.csv"]);
    }

    #[test]
    fn existing_literal_names_win_over_patterns() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "a[1].csv");
        touch(dir.path(), "a1.csv");
        touch(dir.path(), "q?.csv");
        for name in ["a[1].csv", "q?.csv"] {
            let planned = plan_path(name, dir.path(), &real_exists).unwrap();
            assert!(matches!(planned.plan, PathPlan::File(_)), "{name}");
        }
        // Not existing literally: the class matches a1.csv
        assert_eq!(glob(dir.path(), "a[0-9].csv"), vec!["a1.csv"]);
    }

    #[test]
    fn bracketed_parent_directory_is_literal_when_it_exists() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "logs[1]/a.csv");
        touch(dir.path(), "logs1/decoy.csv");
        let planned = plan_path("logs[1]/*.csv", dir.path(), &real_exists).unwrap();
        let NameSource::FixedDirectory(name) = &planned.name_source else {
            panic!("expected a glob");
        };
        assert_eq!(name.as_deref(), Some("logs[1]"));
        let PathPlan::Glob(plan) = planned.plan else {
            panic!("expected a glob");
        };
        assert_eq!(
            names(dir.path(), &expand_glob(&plan).unwrap()),
            vec!["logs[1]/a.csv"]
        );
    }

    fn fixed_name(pattern: &str, cwd: &Path) -> Option<String> {
        let planned = plan_path(pattern, cwd, &real_exists).unwrap();
        let NameSource::FixedDirectory(name) = planned.name_source else {
            panic!("expected a glob: {pattern}");
        };
        name
    }

    #[test]
    fn fixed_directory_name_comes_from_before_the_first_wildcard() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "logs/a.csv");
        assert_eq!(
            fixed_name("logs/app-*.csv", dir.path()).as_deref(),
            Some("logs")
        );
        assert_eq!(
            fixed_name("logs/**/*.csv", dir.path()).as_deref(),
            Some("logs")
        );
        // A bare wildcard takes the working directory's own name
        assert_eq!(
            fixed_name("*.csv", &dir.path().join("logs")).as_deref(),
            Some("logs")
        );
        // The file system root has no name
        assert_eq!(fixed_name("/*.csv", dir.path()), None);
    }

    #[test]
    fn malformed_patterns_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        for pattern in ["a[.csv", "a**.csv", "x/b**/c.csv"] {
            let error = plan_path(pattern, dir.path(), &real_exists).unwrap_err();
            assert!(
                error.to_string().contains("Invalid glob"),
                "{pattern}: {error}"
            );
        }
    }

    #[test]
    fn missing_literal_is_not_found_and_pattern_without_files_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let error = plan_path("nope.csv", dir.path(), &real_exists).unwrap_err();
        assert!(error.to_string().contains("not found"), "{error}");
        assert!(glob(dir.path(), "*.csv").is_empty());
    }

    #[test]
    fn dots_are_folded_in_the_resolved_name() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "logs/a.csv");
        let planned = plan_path("./logs/../logs/*.csv", dir.path(), &real_exists).unwrap();
        assert!(
            planned.resolved.ends_with("/logs/*.csv"),
            "{}",
            planned.resolved
        );
        assert!(!planned.resolved.contains(".."));
    }

    #[test]
    fn existing_directory_is_a_directory_plan() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "d/a.csv");
        let planned = plan_path("d", dir.path(), &real_exists).unwrap();
        assert!(matches!(planned.plan, PathPlan::Directory(_)));
    }
}

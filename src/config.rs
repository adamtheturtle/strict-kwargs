//! Load ``[tool.strict_kwargs]`` from ``pyproject.toml``.

use std::path::{Path, PathBuf};

use clap::ValueEnum as _;
use semver::Version;
use serde::Deserialize;

use crate::error::CheckError;

#[cfg_attr(coverage, coverage(off))]
mod output_format {
    use serde::Deserialize;

    /// Diagnostic output format for `strict-kwargs check`.
    #[derive(
        Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize, clap::ValueEnum,
    )]
    #[serde(rename_all = "kebab-case")]
    pub enum OutputFormat {
        /// Human-oriented `path:line:column: KW001 ...` lines on stdout.
        #[default]
        Full,
        /// A JSON array of structured diagnostics on stdout.
        Json,
        /// GitHub Actions workflow command annotations on stdout.
        Github,
    }
}

pub use output_format::OutputFormat;

/// A diagnostic rule selectable via configuration or the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize, clap::ValueEnum)]
#[serde(rename_all = "UPPERCASE")]
#[value(rename_all = "UPPER")]
pub enum Rule {
    /// Too many positional arguments at a call site.
    Kw001,
    /// Unused `noqa` directives for enabled rules.
    Kw002,
    /// Implicit positional-or-keyword parameters in function definitions.
    Kw003,
    /// Positional fields in generated dataclass initializers.
    Kw004,
}

/// The rules matched by a code, code prefix, or `ALL`.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "String")]
pub struct RuleSelector(Vec<Rule>);

impl TryFrom<String> for RuleSelector {
    type Error = String;

    fn try_from(selector: String) -> Result<Self, Self::Error> {
        let rules: Vec<_> = Rule::value_variants()
            .iter()
            .copied()
            .filter(|rule| match selector.as_str() {
                "ALL" => true,
                "" => false,
                prefix => rule
                    .to_possible_value()
                    .is_some_and(|value| value.get_name().starts_with(prefix)),
            })
            .collect();
        if rules.is_empty() {
            return Err(format!("unknown rule selector {selector:?}"));
        }
        Ok(Self(rules))
    }
}

impl RuleSelector {
    /// Resolve a list of selectors to the rules they enable.
    #[must_use]
    pub fn resolve(selectors: Vec<Self>) -> Vec<Rule> {
        selectors
            .into_iter()
            .flat_map(|selector| selector.0)
            .collect()
    }
}

fn deserialize_selection<'de, D>(deserializer: D) -> Result<Option<Vec<Rule>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<Vec<RuleSelector>>::deserialize(deserializer)
        .map(|selection| selection.map(RuleSelector::resolve))
}

const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Resolved `[tool.strict_kwargs]` configuration.
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent on/off keys read straight from `[tool.strict_kwargs]`"
)]
pub struct Config {
    /// Required `strict-kwargs` version specifier for this project.
    #[serde(default)]
    pub(super) required_version: Option<String>,
    /// Fully-qualified callee names to skip (e.g. `package.module.func`).
    #[serde(default)]
    pub(super) ignore_names: Vec<String>,
    /// Source roots used for first-party import resolution and module-name
    /// derivation, relative to the project root when not absolute.
    #[serde(default)]
    pub(super) src: Vec<PathBuf>,
    /// Directories that should be treated as namespace packages even when
    /// they do not contain `__init__.py`, relative to the project root when
    /// not absolute.
    #[serde(default)]
    pub(super) namespace_packages: Vec<PathBuf>,
    /// Additional path patterns to exclude from project walks, relative to
    /// the project root.
    #[serde(default)]
    pub(super) extend_exclude: Vec<String>,
    /// Apply configured and built-in path exclusions even to explicitly
    /// passed file paths.
    #[serde(default)]
    pub(super) force_exclude: bool,
    /// Directory for the persistent on-disk diagnostic cache.
    ///
    /// This affects where diagnostics are stored, not the diagnostics
    /// themselves, so it is omitted from cache fingerprints.
    #[serde(default, skip_serializing)]
    pub cache_dir: Option<PathBuf>,
    /// Emit verbose resolution diagnostics to stderr.
    #[serde(default)]
    pub(super) debug: bool,
    /// Rewrite dataclass and `NamedTuple` constructor calls whose signatures
    /// were synthesized from class fields.
    #[serde(default)]
    pub fix_synthesized_constructors: bool,
    /// Resolved list of rules to enable, overriding the default and per-rule flags.
    #[serde(default, deserialize_with = "deserialize_selection")]
    pub select: Option<Vec<Rule>>,
    /// Report a `KW002` error for unused strict-kwargs `# noqa` codes.
    ///
    /// This changes which diagnostics are found, so it takes part in cache
    /// fingerprints.
    #[serde(default)]
    pub error_on_unused_noqa: bool,
    /// Require ordinary parameters in project definitions to use `*` or `/`.
    #[serde(default)]
    pub require_explicit_parameter_kinds: bool,
    /// Require generated dataclass initializer fields to be keyword-only.
    #[serde(default)]
    pub require_keyword_only_dataclasses: bool,
    /// Files and directories to check for KW003 and KW004, relative to the project root.
    #[serde(default)]
    pub(super) definition_paths: Vec<PathBuf>,
    /// Fully-qualified definitions exempt from definition rules.
    #[serde(default)]
    pub(super) ignore_definitions: Vec<String>,
    /// Diagnostic output format for `strict-kwargs check`.
    ///
    /// This affects how diagnostics are reported, not which diagnostics are
    /// found, so it is omitted from cache fingerprints.
    #[serde(default, skip_serializing)]
    pub output_format: OutputFormat,
    /// Target `CPython` version for selecting typeshed `sys.version_info`
    /// branches (e.g. `"3.14"`). When unset, defaults to `3.12`, or the
    /// minor encoded in `--python` when that path is versioned.
    #[serde(default)]
    pub target_version: Option<String>,
}

impl Config {
    pub(super) fn rule_enabled(&self, rule: Rule) -> bool {
        self.select.as_ref().map_or_else(
            || match rule {
                Rule::Kw001 => true,
                Rule::Kw002 => self.error_on_unused_noqa,
                Rule::Kw003 => self.require_explicit_parameter_kinds,
                Rule::Kw004 => self.require_keyword_only_dataclasses,
            },
            |selected| selected.contains(&rule),
        )
    }

    /// Load configuration from `pyproject.toml` under `project_root`.
    ///
    /// A missing `pyproject.toml`, or one without a `[tool.strict_kwargs]`
    /// table, yields [`Config::default`] — those are not errors. But a
    /// `pyproject.toml` that exists yet cannot be read or parsed, or whose
    /// `[tool.strict_kwargs]` has the wrong shape or value types, is a hard
    /// error rather than a silent fall back to defaults: that would hide a
    /// misconfigured `ignore_names` in exactly the automated contexts this
    /// tool targets (issue #55).
    ///
    /// # Errors
    ///
    /// Returns [`CheckError::ConfigInvalid`] if `pyproject.toml` exists but
    /// cannot be read, is not valid TOML, or its `[tool.strict_kwargs]`
    /// table is malformed, contains unknown keys, or has wrongly typed
    /// values.
    pub fn load(project_root: &Path) -> Result<Self, CheckError> {
        let pyproject = project_root.join("pyproject.toml");
        if !pyproject.is_file() {
            return Ok(Self::default());
        }
        let contents =
            std::fs::read_to_string(&pyproject).map_err(|error| CheckError::ConfigInvalid {
                path: pyproject.clone(),
                message: format!("could not be read: {error}"),
            })?;
        let config =
            Self::from_pyproject_str(&contents).map_err(|message| CheckError::ConfigInvalid {
                path: pyproject,
                message,
            })?;
        config
            .validate_directory_settings(project_root)
            .map_err(|message| CheckError::ConfigInvalid {
                path: project_root.join("pyproject.toml"),
                message,
            })?;
        Ok(config)
    }

    /// Parse configuration from the contents of a `pyproject.toml`.
    ///
    /// An absent `[tool]`/`[tool.strict_kwargs]` table yields
    /// [`Config::default`] (a project need not configure this tool).
    ///
    /// # Errors
    ///
    /// Returns a human-readable message (phrased to follow the file path,
    /// e.g. `"is not valid TOML: …"`) if `contents` is not valid TOML, if
    /// `[tool.strict_kwargs]` is present but not a table, or if its value
    /// types do not match the schema (e.g. `ignore_names` not a list).
    fn from_pyproject_str(contents: &str) -> Result<Self, String> {
        let document = contents
            .parse::<toml::Table>()
            .map_err(|error| format!("is not valid TOML: {error}"))?;
        // An absent `[tool]` (or a `tool` that is not a table) just means
        // this project does not configure strict-kwargs — not an error.
        let Some(tool) = document.get("tool").and_then(toml::Value::as_table) else {
            return Ok(Self::default());
        };
        let Some(strict) = tool.get("strict_kwargs") else {
            return Ok(Self::default());
        };
        if !strict.is_table() {
            return Err(format!(
                "`[tool.strict_kwargs]` must be a table, found {}",
                strict.type_str()
            ));
        }
        let config: Self = strict
            .clone()
            .try_into()
            .map_err(|error| format!("has an invalid `[tool.strict_kwargs]` table: {error}"))?;
        if let Some(required_version) = &config.required_version {
            validate_required_version(required_version, CURRENT_VERSION)?;
        }
        Ok(config)
    }

    /// Whether `fullname` is in the configured ignore list.
    #[must_use]
    pub(super) fn is_ignored(&self, fullname: &str) -> bool {
        self.ignore_names.iter().any(|name| name == fullname)
    }

    fn validate_directory_settings(&self, project_root: &Path) -> Result<(), String> {
        for (setting, paths) in [
            ("src", self.src.as_slice()),
            ("namespace_packages", self.namespace_packages.as_slice()),
        ] {
            for configured in paths {
                let resolved = resolve_configured_path(project_root, configured);
                if !resolved.is_dir() {
                    return Err(format!(
                        "`[tool.strict_kwargs].{setting}` entry `{}` must be an existing directory",
                        configured.display()
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Resolved source-root configuration for a project.
#[derive(Debug)]
pub struct SourceRoots<'a> {
    project_root: &'a Path,
    default_root: Option<&'a Path>,
    first_party: Vec<PathBuf>,
    namespace_packages: Vec<PathBuf>,
}

impl<'a> SourceRoots<'a> {
    pub fn from_config(project_root: &'a Path, config: &Config) -> Self {
        if config.src.is_empty() && config.namespace_packages.is_empty() {
            return Self {
                project_root,
                default_root: Some(project_root),
                first_party: Vec::new(),
                namespace_packages: Vec::new(),
            };
        }

        // Preserve configured `src` order: import resolution walks roots like
        // ``sys.path``. Do not sort by path; that would prefer ``zsrc`` over
        // ``asrc`` and discard the user's search order (issue #633).
        // Configured roots come first and the repository root is the final
        // fallback. Putting the root first resolved a module that exists in
        // both places from the root, shadowing the earlier `src` entry
        // (issue #1086).
        let mut first_party = Vec::with_capacity(config.src.len() + 1);
        for path in &config.src {
            let resolved = resolve_configured_path(project_root, path);
            if !first_party.iter().any(|root| root == &resolved) {
                first_party.push(resolved);
            }
        }
        if !first_party.iter().any(|root| root == project_root) {
            first_party.push(project_root.to_path_buf());
        }

        let mut namespace_packages: Vec<PathBuf> = Vec::new();
        for path in &config.namespace_packages {
            let resolved = resolve_configured_path(project_root, path);
            if !namespace_packages.iter().any(|root| root == &resolved) {
                namespace_packages.push(resolved);
            }
        }

        Self {
            project_root,
            default_root: None,
            first_party,
            namespace_packages,
        }
    }

    pub(super) fn first_party_for_resolution(&self) -> Vec<PathBuf> {
        if let Some(root) = self.default_root {
            vec![root.to_path_buf()]
        } else {
            self.first_party.clone()
        }
    }

    #[cfg(test)]
    fn first_party(&self) -> Vec<PathBuf> {
        self.first_party_for_resolution()
    }

    pub fn namespace_packages(&self) -> &[PathBuf] {
        &self.namespace_packages
    }

    /// Whether a configured definition path contains this file.
    pub fn is_definition_path(&self, path: &Path, config: &Config) -> bool {
        if config.definition_paths.is_empty() {
            return true;
        }
        let matches = |relative: &Path| {
            config.definition_paths.iter().any(|configured| {
                relative.starts_with(configured.strip_prefix(".").unwrap_or(configured))
            })
        };
        path.strip_prefix(self.project_root).map_or_else(
            |_| {
                // Explicit arguments keep their spelling for diagnostics. A
                // bare relative path need not start with the discovered `.`
                // root, and an explicit root may use an absolute path.
                self.project_root
                    .canonicalize()
                    .ok()
                    .zip(path.canonicalize().ok())
                    .is_some_and(|(root, file)| file.strip_prefix(root).is_ok_and(matches))
            },
            matches,
        )
    }

    pub fn module_name_for_path(&self, path: &Path) -> String {
        let relative = if let Some(root) = self.default_root {
            path.strip_prefix(root).unwrap_or(path)
        } else {
            // Prefer the longest matching root so a nested configured `src/`
            // still strips correctly even though resolution order is
            // config-order rather than depth-order.
            self.first_party
                .iter()
                .filter_map(|root| {
                    path.strip_prefix(root)
                        .ok()
                        .map(|relative| (root.components().count(), relative))
                })
                .max_by_key(|(depth, _)| *depth)
                .map_or(path, |(_, relative)| relative)
        }
        .with_extension("");
        let mut parts: Vec<String> = relative
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        // ``pkg/__init__.py`` is the module ``pkg``, not ``pkg.__init__``.
        if parts.last().map(String::as_str) == Some("__init__") {
            parts.pop();
        }
        parts.join(".")
    }
}

fn resolve_configured_path(project_root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else if path.as_os_str().is_empty() || path == Path::new(".") {
        project_root.to_path_buf()
    } else {
        project_root.join(path)
    }
}

fn validate_required_version(required_version: &str, current_version: &str) -> Result<(), String> {
    let required_version = required_version.trim();
    if required_version.is_empty() {
        return Err(
            "`required_version` must be an exact version or a `>=` version specifier".to_owned(),
        );
    }
    let current = parse_version(current_version, "current strict-kwargs version")?;
    if let Some(minimum) = required_version.strip_prefix(">=") {
        let minimum = parse_version(minimum.trim(), "`required_version` minimum")?;
        if minimum_required_version_is_satisfied(&current, &minimum) {
            return Ok(());
        }
        return Err(format!(
            "`required_version = \"{required_version}\"` is not satisfied by strict-kwargs \
             {current_version}; install a compatible strict-kwargs version or update the setting"
        ));
    }
    if required_version.starts_with(['<', '>', '=', '~', '^']) {
        return Err(format!(
            "`required_version = \"{required_version}\"` uses unsupported syntax; supported \
             forms are exact versions and `>=`"
        ));
    }
    let exact = parse_version(required_version, "`required_version`")?;
    if current == exact {
        return Ok(());
    }
    Err(format!(
        "`required_version = \"{required_version}\"` is not satisfied by strict-kwargs \
         {current_version}; install strict-kwargs {required_version} or update the setting"
    ))
}

fn minimum_required_version_is_satisfied(current: &Version, minimum: &Version) -> bool {
    let same_base = current.major == minimum.major
        && current.minor == minimum.minor
        && current.patch == minimum.patch;
    let minimum_is_post = minimum
        .pre
        .as_str()
        .split('.')
        .next()
        .is_some_and(|identifier| identifier == "post");
    // SemVer calls every prerelease older than its bare release, but this
    // project documents `-post.N` as a post-release suffix. Apply that one
    // ordering correction before the ordinary SemVer comparison.
    if same_base && current.pre.is_empty() && minimum_is_post {
        return false;
    }
    if current >= minimum {
        return true;
    }
    minimum.pre.is_empty()
        && same_base
        && current
            .pre
            .as_str()
            .split('.')
            .next()
            .is_some_and(|identifier| identifier == "post")
}

fn parse_version(version: &str, label: &str) -> Result<Version, String> {
    Version::parse(version).map_err(|error| {
        format!("{label} must be a valid version like `2026.5.19-post.3`: {error}")
    })
}

fn dot_for_empty(path: PathBuf) -> PathBuf {
    if path.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        path
    }
}

/// Discover project root by walking up from ``start`` looking for ``pyproject.toml``.
#[must_use]
pub fn find_project_root(start: &Path) -> PathBuf {
    // Falling back to the directory the walk began in, rather than to
    // ``start`` itself, keeps every path in one directory agreeing on a root
    // when no ``pyproject.toml`` is found. Falling back to a file path would
    // also name a root that is not a directory.
    let base = if start.is_file() {
        start.parent().unwrap_or(start).to_path_buf()
    } else {
        start.to_path_buf()
    };
    let mut current = base.clone();
    loop {
        if current.join("pyproject.toml").is_file() {
            return dot_for_empty(current);
        }
        if !current.pop() {
            return dot_for_empty(base);
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn parses_strict_kwargs_table() {
        let config = Config::from_pyproject_str(
            r#"
      [tool.strict_kwargs]
      ignore_names = ["main.func", "builtins.str"]
      src = ["src", "lib"]
      namespace_packages = ["src/airflow/providers"]
      extend_exclude = ["generated", "vendor"]
      force_exclude = true
      cache_dir = ".strict-kwargs-cache"
      debug = true
      fix_synthesized_constructors = true
      error_on_unused_noqa = true
      output_format = "json"
      "#,
        )
        .expect("valid config");
        assert_eq!(
            config.ignore_names,
            vec!["main.func".to_string(), "builtins.str".to_string()]
        );
        assert_eq!(config.src, vec![PathBuf::from("src"), PathBuf::from("lib")]);
        assert_eq!(
            config.namespace_packages,
            vec![PathBuf::from("src/airflow/providers")]
        );
        let json = serde_json::to_string(&config).expect("serialize config");
        assert!(json.contains(r#""src":["src","lib"]"#), "json: {json}");
        assert!(
            json.contains(r#""namespace_packages":["src/airflow/providers"]"#),
            "json: {json}"
        );
        assert_eq!(
            config.extend_exclude,
            vec!["generated".to_string(), "vendor".to_string()]
        );
        assert!(config.force_exclude);
        assert_eq!(
            config.cache_dir,
            Some(PathBuf::from(".strict-kwargs-cache"))
        );
        assert!(config.debug);
        assert!(config.fix_synthesized_constructors);
        assert!(config.error_on_unused_noqa);
        // The rule changes which diagnostics are found, so it must reach the
        // cache fingerprint.
        assert!(
            json.contains(r#""error_on_unused_noqa":true"#),
            "json: {json}"
        );
        assert_eq!(config.output_format, OutputFormat::Json);
    }

    #[test]
    fn absent_table_is_default_not_an_error() {
        // No `[tool]` table at all.
        assert_eq!(
            Config::from_pyproject_str("[project]\nname = \"x\"\n")
                .expect("absent table is not an error")
                .ignore_names
                .len(),
            0
        );
        // `tool` present but not a table (so it cannot hold our subtable).
        assert_eq!(
            Config::from_pyproject_str("tool = 5\n")
                .expect("non-table `tool` is not our concern")
                .ignore_names
                .len(),
            0
        );
        // `[tool]` present but no `strict_kwargs` key.
        let config =
            Config::from_pyproject_str("[tool.other]\nk = 1\n").expect("absent subtable is fine");
        assert_eq!(config.ignore_names.len(), 0);
        assert_eq!(config.src.len(), 0);
        assert_eq!(config.namespace_packages.len(), 0);
        assert_eq!(config.extend_exclude.len(), 0);
        assert!(!config.force_exclude);
        assert!(config.required_version.is_none());
        assert_eq!(config.cache_dir, None);
        assert!(!config.debug);
        assert!(!config.fix_synthesized_constructors);
        assert_eq!(config.output_format, OutputFormat::Full);
    }

    #[test]
    fn unparsable_toml_is_an_error() {
        let message = Config::from_pyproject_str("this is not toml = =")
            .expect_err("broken TOML must be reported");
        assert!(message.contains("not valid TOML"), "message: {message}");
    }

    #[test]
    fn strict_kwargs_not_a_table_is_an_error() {
        // `strict_kwargs` present but the wrong shape (string, not a table).
        let message = Config::from_pyproject_str("[tool]\nstrict_kwargs = \"oops\"\n")
            .expect_err("wrong-shaped table must be reported");
        assert!(message.contains("must be a table"), "message: {message}");
        assert!(message.contains("string"), "message: {message}");
    }

    #[test]
    fn wrong_value_type_is_an_error() {
        // The table exists but `ignore_names` is a string, not a list — the
        // exact silent-misconfiguration case from issue #55.
        let message =
            Config::from_pyproject_str("[tool.strict_kwargs]\nignore_names = \"not-a-list\"\n")
                .expect_err("wrong value type must be reported");
        assert!(
            message.contains("invalid `[tool.strict_kwargs]` table"),
            "message: {message}"
        );
    }

    #[test]
    fn unknown_key_is_an_error() {
        let message =
            Config::from_pyproject_str("[tool.strict_kwargs]\nignore_nams = [\"main.f\"]\n")
                .expect_err("unknown keys must be reported");
        assert!(
            message.contains("invalid `[tool.strict_kwargs]` table"),
            "message: {message}"
        );
        assert!(
            message.contains(&["ignore_", "na", "ms"].concat()),
            "message: {message}"
        );
    }

    #[test]
    fn wrong_fix_synthesized_constructors_type_is_an_error() {
        let message = Config::from_pyproject_str(
            "[tool.strict_kwargs]\nfix_synthesized_constructors = \"yes\"\n",
        )
        .expect_err("wrong value type must be reported");
        assert!(
            message.contains("invalid `[tool.strict_kwargs]` table"),
            "message: {message}"
        );
    }

    #[test]
    fn wrong_file_selection_types_are_errors() {
        for contents in [
            "[tool.strict_kwargs]\nextend_exclude = \"generated\"\n",
            "[tool.strict_kwargs]\nforce_exclude = \"yes\"\n",
            "[tool.strict_kwargs]\nsrc = \"src\"\n",
            "[tool.strict_kwargs]\nnamespace_packages = \"pkg\"\n",
        ] {
            let message =
                Config::from_pyproject_str(contents).expect_err("wrong value type must error");
            assert!(
                message.contains("invalid `[tool.strict_kwargs]` table"),
                "message: {message}"
            );
        }
    }

    #[test]
    fn wrong_output_format_value_is_an_error() {
        let message = Config::from_pyproject_str("[tool.strict_kwargs]\noutput_format = \"xml\"\n")
            .expect_err("wrong value must be reported");
        assert!(
            message.contains("invalid `[tool.strict_kwargs]` table"),
            "message: {message}"
        );
    }

    #[test]
    fn wrong_cache_dir_type_is_an_error() {
        let message = Config::from_pyproject_str("[tool.strict_kwargs]\ncache_dir = [\"dir\"]\n")
            .expect_err("wrong value type must be reported");
        assert!(
            message.contains("invalid `[tool.strict_kwargs]` table"),
            "message: {message}"
        );
    }

    #[test]
    fn explicit_full_output_format_is_valid() {
        let config = Config::from_pyproject_str("[tool.strict_kwargs]\noutput_format = \"full\"\n")
            .expect("full output format is valid");
        assert_eq!(config.output_format, OutputFormat::Full);
    }

    #[test]
    fn output_format_is_not_serialized_for_cache_fingerprints() {
        let full = Config {
            output_format: OutputFormat::Full,
            ..Config::default()
        };
        let json = Config {
            output_format: OutputFormat::Json,
            ..Config::default()
        };

        assert_eq!(
            serde_json::to_string(&full).expect("serialize config"),
            serde_json::to_string(&json).expect("serialize config")
        );
    }

    #[test]
    fn source_roots_resolve_relative_paths_and_strip_longest_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = Config {
            src: vec![PathBuf::from("lib"), PathBuf::from("src")],
            namespace_packages: vec![PathBuf::from("src/airflow/providers")],
            ..Config::default()
        };
        let roots = SourceRoots::from_config(dir.path(), &config);
        assert!(format!("{roots:?}").contains("first_party"));

        assert_eq!(
            roots.first_party(),
            &[
                dir.path().join("lib"),
                dir.path().join("src"),
                dir.path().to_path_buf(),
            ]
        );
        assert_eq!(
            roots.namespace_packages(),
            &[dir.path().join("src/airflow/providers")]
        );
        assert_eq!(
            roots.module_name_for_path(&dir.path().join("src/pkg/mod.py")),
            "pkg.mod"
        );
        assert_eq!(
            roots.module_name_for_path(&dir.path().join("pkg/mod.py")),
            "pkg.mod"
        );
        assert_eq!(
            roots.module_name_for_path(&dir.path().join("src/pkg/__init__.py")),
            "pkg"
        );
    }

    /// Configured roots keep their order and precede the repository root,
    /// which is the fallback (issues #633 and #1086).
    #[test]
    fn source_roots_preserve_configured_src_search_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = Config {
            src: vec![PathBuf::from("asrc"), PathBuf::from("zsrc")],
            ..Config::default()
        };
        let roots = SourceRoots::from_config(dir.path(), &config);
        assert_eq!(
            roots.first_party(),
            &[
                dir.path().join("asrc"),
                dir.path().join("zsrc"),
                dir.path().to_path_buf(),
            ]
        );
    }

    /// A configured root that *is* the repository root keeps its configured
    /// position instead of being appended a second time as the fallback
    /// (issue #1086).
    #[test]
    fn source_roots_do_not_repeat_a_configured_repository_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = Config {
            src: vec![PathBuf::from("."), PathBuf::from("src")],
            ..Config::default()
        };
        let roots = SourceRoots::from_config(dir.path(), &config);
        assert_eq!(
            roots.first_party(),
            &[dir.path().to_path_buf(), dir.path().join("src")]
        );
    }

    #[test]
    fn source_roots_dedupe_preserving_order_and_longest_prefix() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = Config {
            src: vec![
                PathBuf::from("asrc"),
                PathBuf::from("asrc"),
                PathBuf::from("zsrc"),
            ],
            namespace_packages: vec![PathBuf::from("ns"), PathBuf::from("ns")],
            ..Config::default()
        };
        let roots = SourceRoots::from_config(dir.path(), &config);
        assert_eq!(
            roots.first_party(),
            &[
                dir.path().join("asrc"),
                dir.path().join("zsrc"),
                dir.path().to_path_buf(),
            ]
        );
        assert_eq!(roots.namespace_packages(), &[dir.path().join("ns")]);
        assert_eq!(
            roots.module_name_for_path(&dir.path().join("asrc/pkg/mod.py")),
            "pkg.mod"
        );
        // Relative path that is not under any configured root still strips via
        // the unmatched-path fallback (covers map_or).
        assert_eq!(
            roots.module_name_for_path(Path::new("not-under-any-root/pkg/mod.py")),
            "not-under-any-root.pkg.mod"
        );
    }

    #[test]
    fn source_roots_support_namespace_packages_without_extra_source_roots() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = Config {
            namespace_packages: vec![PathBuf::from("vendor/pkg")],
            ..Config::default()
        };
        let roots = SourceRoots::from_config(dir.path(), &config);

        assert_eq!(roots.first_party(), &[dir.path().to_path_buf()]);
        assert_eq!(roots.namespace_packages(), &[dir.path().join("vendor/pkg")]);
    }

    #[test]
    fn resolve_configured_path_handles_absolute_root_alias_and_relative_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let absolute = root.join("absolute-src");

        assert_eq!(resolve_configured_path(root, &absolute), absolute);
        assert_eq!(resolve_configured_path(root, Path::new("")), root);
        assert_eq!(resolve_configured_path(root, Path::new(".")), root);
        assert_eq!(
            resolve_configured_path(root, Path::new("relative-src")),
            root.join("relative-src")
        );
    }

    // `from_pyproject_str` validates `required_version` against the binary.
    // Use synthetic versions in `validate_required_version` tests; integration
    // tests here must omit the field, use `>=` with an old floor, or pin
    // `env!("CARGO_PKG_VERSION")` so releases do not break unrelated parsing tests.
    #[test]
    fn exact_required_version_can_match_current_version() {
        let config = Config::from_pyproject_str(&format!(
            "[tool.strict_kwargs]\nrequired_version = \"{}\"\n",
            env!("CARGO_PKG_VERSION")
        ))
        .expect("current exact version is valid");
        assert_eq!(
            config.required_version,
            Some(env!("CARGO_PKG_VERSION").to_string())
        );
    }

    #[test]
    fn minimum_required_version_can_match_current_version() {
        let config = Config::from_pyproject_str(&format!(
            "[tool.strict_kwargs]\nrequired_version = \">={}\"\n",
            env!("CARGO_PKG_VERSION")
        ))
        .expect("current minimum version is valid");
        assert_eq!(
            config.required_version,
            Some(format!(">={}", env!("CARGO_PKG_VERSION")))
        );
    }

    #[test]
    fn minimum_required_version_can_be_older_than_current_version() {
        validate_required_version(">=2026.5.19-post.2", "2026.5.19-post.3")
            .expect("older minimum is satisfied");
    }

    #[test]
    fn bare_minimum_required_version_accepts_matching_post_release() {
        validate_required_version(">=2026.5.19", "2026.5.19-post.3")
            .expect("post release satisfies its calendar-version minimum");
    }

    #[test]
    fn bare_minimum_required_version_rejects_non_post_prerelease() {
        let message = validate_required_version(">=2026.5.19", "2026.5.19-alpha.1")
            .expect_err("non-post prerelease must stay below the bare release");
        assert!(message.contains("required_version"), "message: {message}");
        assert!(message.contains("not satisfied"), "message: {message}");
    }

    #[test]
    fn bare_minimum_required_version_rejects_post_release_before_required_base() {
        for required_version in [">=2027.5.19", ">=2026.6.19", ">=2026.5.20"] {
            let message = validate_required_version(required_version, "2026.5.19-post.3")
                .expect_err("post release must not satisfy a newer base version");
            assert!(message.contains("required_version"), "message: {message}");
            assert!(message.contains("not satisfied"), "message: {message}");
        }
    }

    #[test]
    fn required_version_rejects_too_old_binary() {
        let message = validate_required_version(">=2026.5.19-post.4", "2026.5.19-post.3")
            .expect_err("too-old binary must be rejected");
        assert!(message.contains("required_version"), "message: {message}");
        assert!(message.contains("not satisfied"), "message: {message}");
        assert!(message.contains("2026.5.19-post.3"), "message: {message}");
    }

    #[test]
    fn base_release_does_not_satisfy_post_release_minimum() {
        let message = validate_required_version(">=2026.8.16-post.1", "2026.8.16")
            .expect_err("base release is older than its post release");
        assert!(message.contains("not satisfied"), "message: {message}");
    }

    #[test]
    fn non_post_prerelease_minimum_is_satisfied_by_its_base_release() {
        // Reaches the post-release ordering correction with a minimum whose
        // prerelease is *not* `post`, so the correction does not apply and
        // ordinary SemVer ordering decides. Stated with synthetic versions:
        // pinning `CARGO_PKG_VERSION` made this outcome depend on whether the
        // release in hand carried a `-post.N` suffix, and the gate broke on
        // the first release that did.
        validate_required_version(">=2026.5.19-alpha.1", "2026.5.19")
            .expect("a base release is newer than its own alpha");
    }

    #[test]
    fn required_version_rejects_empty_specifier() {
        let message = validate_required_version("   ", "2026.5.19-post.3")
            .expect_err("empty specifier must be rejected");
        assert!(message.contains("required_version"), "message: {message}");
        assert!(message.contains("exact version"), "message: {message}");
        assert!(message.contains(">="), "message: {message}");
    }

    #[test]
    fn required_version_rejects_wrong_exact_version() {
        let message = validate_required_version("2026.5.19-post.4", "2026.5.19-post.3")
            .expect_err("wrong exact version must be rejected");
        assert!(message.contains("required_version"), "message: {message}");
        assert!(message.contains("not satisfied"), "message: {message}");
        assert!(message.contains("2026.5.19-post.4"), "message: {message}");
    }

    #[test]
    fn required_version_rejects_unsupported_syntax() {
        for specifier in [
            "<2026.5.19",
            ">2026.5.19",
            "=2026.5.19",
            "~=2026.5.19",
            "^2026.5.19",
        ] {
            let message = validate_required_version(specifier, "2026.5.19-post.3")
                .expect_err("unsupported syntax must be rejected");
            assert!(message.contains("unsupported syntax"), "message: {message}");
            assert!(message.contains("exact versions"), "message: {message}");
            assert!(message.contains(">="), "message: {message}");
        }
    }

    #[test]
    fn required_version_rejects_invalid_version() {
        let message = validate_required_version(">=definitely-not-a-version", "2026.5.19-post.3")
            .expect_err("invalid version must be rejected");
        assert!(
            message.contains("must be a valid version"),
            "message: {message}"
        );
    }

    #[test]
    fn required_version_rejects_invalid_exact_version() {
        let message = validate_required_version("definitely-not-a-version", "2026.5.19-post.3")
            .expect_err("invalid exact version must be rejected");
        assert!(
            message.contains("must be a valid version"),
            "message: {message}"
        );
    }

    #[test]
    fn required_version_rejects_invalid_current_version() {
        let message = validate_required_version(">=2026.5.19-post.3", "not-a-version")
            .expect_err("invalid current version must be reported");
        assert!(message.contains("current strict-kwargs version"));
        assert!(
            message.contains("must be a valid version"),
            "message: {message}"
        );
    }

    #[test]
    fn wrong_required_version_type_is_an_error() {
        let message = Config::from_pyproject_str("[tool.strict_kwargs]\nrequired_version = 7\n")
            .expect_err("wrong value type must be reported");
        assert!(
            message.contains("invalid `[tool.strict_kwargs]` table"),
            "message: {message}"
        );
    }

    #[test]
    fn is_ignored_matches_exact_names() {
        let config = Config::from_pyproject_str("[tool.strict_kwargs]\nignore_names = [\"a.b\"]\n")
            .expect("valid config");
        assert!(config.is_ignored("a.b"));
        assert!(!config.is_ignored("a.c"));
    }

    #[test]
    fn load_missing_pyproject_is_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = Config::load(dir.path()).expect("missing file is not an error");
        assert_eq!(config.ignore_names.len(), 0);
        assert!(!config.debug);
        assert!(!config.fix_synthesized_constructors);
    }

    #[test]
    fn load_reads_pyproject_from_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.strict_kwargs]\nignore_names = [\"pkg.f\"]\n",
        )
        .expect("write");
        let config = Config::load(dir.path()).expect("valid config");
        assert_eq!(config.ignore_names, vec!["pkg.f".to_string()]);
    }

    #[test]
    fn load_accepts_valid_directory_settings() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("pkg")).expect("mkdir");
        std::fs::create_dir(dir.path().join("ns")).expect("mkdir");
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.strict_kwargs]\nsrc = [\"pkg\"]\nnamespace_packages = [\"ns\"]\n",
        )
        .expect("write");
        Config::load(dir.path()).expect("valid directories must load");
    }

    #[test]
    fn load_rejects_invalid_directory_settings() {
        for (setting, entry) in [
            ("src", "missing-src"),
            ("namespace_packages", "missing-namespace"),
            ("src", "main.py"),
            ("namespace_packages", "main.py"),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            std::fs::write(dir.path().join("main.py"), "").expect("write");
            std::fs::write(
                dir.path().join("pyproject.toml"),
                format!("[tool.strict_kwargs]\n{setting} = [\"{entry}\"]\n"),
            )
            .expect("write");
            let error = Config::load(dir.path()).expect_err("invalid directory must fail");
            let CheckError::ConfigInvalid { message, .. } = error else {
                panic!("expected ConfigInvalid, got {error:?}");
            };
            assert!(message.contains(setting), "message: {message}");
            assert!(message.contains(entry), "message: {message}");
            assert!(message.contains("existing directory"), "message: {message}");
        }
    }

    #[test]
    fn load_reads_cache_dir_from_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.strict_kwargs]\ncache_dir = \".strict-kwargs-cache\"\n",
        )
        .expect("write");
        let config = Config::load(dir.path()).expect("valid config");
        assert_eq!(
            config.cache_dir,
            Some(PathBuf::from(".strict-kwargs-cache"))
        );
    }

    #[test]
    fn load_reads_fix_synthesized_constructors_from_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.strict_kwargs]\nfix_synthesized_constructors = true\n",
        )
        .expect("write");
        let config = Config::load(dir.path()).expect("valid config");
        assert!(config.fix_synthesized_constructors);
    }

    #[test]
    fn load_reads_output_format_from_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.strict_kwargs]\noutput_format = \"github\"\n",
        )
        .expect("write");
        let config = Config::load(dir.path()).expect("valid config");
        assert_eq!(config.output_format, OutputFormat::Github);
    }

    #[test]
    fn load_unreadable_pyproject_is_an_error() {
        // `pyproject.toml` exists (so `is_file()` is true) but is not valid
        // UTF-8, so `read_to_string` fails: a hard error (the file is there
        // but we cannot honour it), not a silent default (issue #55).
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("pyproject.toml"), [0xff, 0xfe, 0x00]).expect("write");
        let error = Config::load(dir.path()).expect_err("unreadable file must be reported");
        match error {
            CheckError::ConfigInvalid { message, .. } => {
                assert!(message.contains("could not be read"), "message: {message}");
            }
            other => panic!("expected ConfigInvalid, got {other:?}"),
        }
    }

    #[test]
    fn load_malformed_pyproject_is_an_error() {
        // Exercises `load`'s `from_pyproject_str` error mapping (path is
        // attached to the message).
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.strict_kwargs]\nignore_names = 7\n",
        )
        .expect("write");
        let error = Config::load(dir.path()).expect_err("bad config must be reported");
        match error {
            CheckError::ConfigInvalid { path, message } => {
                assert!(path.ends_with("pyproject.toml"));
                assert!(
                    message.contains("invalid `[tool.strict_kwargs]` table"),
                    "message: {message}"
                );
            }
            other => panic!("expected ConfigInvalid, got {other:?}"),
        }
    }

    #[test]
    fn find_project_root_walks_up_from_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(root.join("pyproject.toml"), "[project]\n").expect("write");
        let nested = root.join("a").join("b");
        std::fs::create_dir_all(&nested).expect("mkdir");
        let file = nested.join("main.py");
        std::fs::write(&file, "").expect("write");

        // From a nested file: walk up to the directory holding pyproject.toml.
        assert_eq!(find_project_root(&file), root);
        // From a directory: same result.
        assert_eq!(find_project_root(&nested), root);
    }

    #[test]
    fn find_project_root_for_relative_file_in_current_directory_returns_dot() {
        assert_eq!(
            find_project_root(Path::new("src/config.rs")),
            PathBuf::from(".")
        );
        assert_eq!(
            find_project_root(Path::new("pyproject.toml")),
            PathBuf::from(".")
        );
    }

    #[test]
    fn find_project_root_without_pyproject_returns_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        let start = dir.path().join("no_pyproject");
        std::fs::create_dir_all(&start).expect("mkdir");
        assert_eq!(find_project_root(&start), start);
    }
}

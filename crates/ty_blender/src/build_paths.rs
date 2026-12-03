//! Which files of an extension its build ships: the `[build]` table of `blender_manifest.toml`.
//!
//! `blender --command extension build` puts into the package either exactly the files `paths` lists,
//! or every file under the extension's folder that `paths_exclude_pattern` does not exclude, and with
//! no `[build]` table the files that a few default patterns do not exclude
//! (the `build` sub-command in `bl_pkg/cli/blender_ext.py`). The checker leaves the files a build would not ship
//! out of what the add-on does: a check script or a test next to the add-on's code is never
//! imported by Blender.

use regex::Regex;

/// The `[build]` rules of an extension, as the build applies them to its `.py` files.
#[derive(Clone, Debug, PartialEq, Eq, get_size2::GetSize)]
pub enum BuildPaths {
    /// Every file ships (a Legacy add-on, or a `[build]` table the build refuses).
    All,
    /// `paths`: exactly these files ship, relative to the extension's folder. A listed folder ships
    /// as an empty entry: the build does not recurse into it.
    Listed(Box<[String]>),
    /// `paths_exclude_pattern` (or the build's defaults): every file the patterns do not exclude.
    Excluded(PathPatterns),
}

impl Default for BuildPaths {
    fn default() -> Self {
        Self::All
    }
}

impl BuildPaths {
    /// The patterns the build excludes when the manifest has no `[build]` table.
    pub const DEFAULT_EXCLUDE: [&str; 4] = ["__pycache__/", ".*", "/*.zip", "*.blend[1-9]"];

    /// The rules of an extension's `[build]` table; with no table (`None`), the build's default
    /// excludes.
    pub fn from_table(build: Option<&toml::Table>) -> Self {
        let Some(build) = build else {
            return Self::Excluded(PathPatterns::new(Self::DEFAULT_EXCLUDE));
        };
        let strings = |key: &str| {
            build.get(key).map(|value| {
                value.as_array().map(|items| {
                    items
                        .iter()
                        .filter_map(toml::Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
            })
        };
        // An empty list counts as missing (`if value := ...` in the build).
        let paths = strings("paths").filter(|paths| paths.as_ref().is_none_or(|p| !p.is_empty()));
        let excluded = strings("paths_exclude_pattern")
            .filter(|patterns| patterns.as_ref().is_none_or(|p| !p.is_empty()));
        match (paths, excluded) {
            (Some(Some(paths)), None) => Self::Listed(
                paths
                    .iter()
                    .map(|path| normalized_listed_path(path))
                    .collect(),
            ),
            (None, Some(Some(patterns))) => Self::Excluded(PathPatterns::new(patterns)),
            // Neither key: the build only skips dot-files.
            (None, None) => Self::Excluded(PathPatterns::new([".*"])),
            // Both keys, or a value that is not a list: the build refuses the manifest.
            _ => Self::All,
        }
    }

    /// Whether the build ships the file at `relative` (forward slashes, relative to the extension's
    /// folder).
    pub fn ships_file(&self, relative: &str) -> bool {
        match self {
            Self::All => true,
            Self::Listed(paths) => paths.iter().any(|path| path == relative),
            Self::Excluded(patterns) => !patterns.matches(relative),
        }
    }

    /// Whether the build looks into the folder at `relative`: an excluded folder is skipped whole.
    pub fn enters_folder(&self, relative: &str) -> bool {
        match self {
            Self::All | Self::Listed(_) => true,
            Self::Excluded(patterns) => !patterns.matches(&format!("{relative}/")),
        }
    }
}

/// A `paths` entry as the build compares it: duplicate slashes and a leading `./` removed.
fn normalized_listed_path(path: &str) -> String {
    let mut path = path.to_string();
    while path.contains("//") {
        path = path.replace("//", "/");
    }
    while let Some(rest) = path.strip_prefix("./") {
        path = rest.to_string();
    }
    path
}

/// The `paths_exclude_pattern` of an extension: `.gitignore`-like patterns, as Blender's
/// `PathPatternMatch` reads them. A path matches when a pattern matches it and no negated (`!`)
/// pattern does, whatever their order.
#[derive(Clone, Debug, get_size2::GetSize)]
pub struct PathPatterns {
    patterns: Box<[String]>,
    #[get_size(ignore)]
    included: Option<Regex>,
    #[get_size(ignore)]
    negated: Option<Regex>,
}

impl PartialEq for PathPatterns {
    fn eq(&self, other: &Self) -> bool {
        self.patterns == other.patterns
    }
}

impl Eq for PathPatterns {}

impl PathPatterns {
    /// The patterns as `paths_exclude_pattern` lists them, each compiled as `PathPatternMatch` does.
    pub fn new<S: AsRef<str>>(patterns: impl IntoIterator<Item = S>) -> Self {
        let patterns: Box<[String]> = patterns
            .into_iter()
            .map(|pattern| pattern.as_ref().to_string())
            .collect();
        let mut included = Vec::new();
        let mut negated = Vec::new();
        for pattern in &patterns {
            let (list, pattern) = match pattern.strip_prefix('!') {
                Some(_) => (&mut negated, pattern.trim_start_matches('!')),
                None => (&mut included, pattern.as_str()),
            };
            if !pattern.is_empty() {
                list.push(pattern_regex(pattern));
            }
        }
        let compile = |list: &[String]| {
            (!list.is_empty())
                .then(|| Regex::new(&format!("(?m)\\A(?:{})", list.join("|"))).ok())
                .flatten()
        };
        Self {
            included: compile(&included),
            negated: compile(&negated),
            patterns,
        }
    }

    /// Whether `path` (forward slashes, relative, a folder ending with `/`) matches.
    pub fn matches(&self, path: &str) -> bool {
        let mut tested = path.trim_end_matches('/').replace('/', "\n");
        if path.ends_with('/') {
            tested.push('/');
        }
        let hit =
            |regex: &Option<Regex>| regex.as_ref().is_some_and(|regex| regex.is_match(&tested));
        hit(&self.included) && !hit(&self.negated)
    }
}

/// The regular expression of one pattern, following `PathPatternMatch._pattern_match_as_regex_single`:
/// path separators become newlines, so that `*` never crosses one.
fn pattern_regex(pattern: &str) -> String {
    let mut pattern = pattern
        .strip_prefix("\\!")
        .map_or_else(|| pattern.to_string(), |rest| format!("!{rest}"));
    while pattern.contains("//") {
        pattern = pattern.replace("//", "/");
    }
    loop {
        if let Some(rest) = pattern.strip_suffix("/**/") {
            pattern = format!("{rest}/");
        } else if let Some(rest) = pattern.strip_suffix("/**") {
            pattern = format!("{rest}/");
        } else {
            break;
        }
    }
    loop {
        if let Some(rest) = pattern.strip_prefix("/**/") {
            pattern = rest.to_string();
        } else if let Some(rest) = pattern.strip_prefix("**/") {
            pattern = rest.to_string();
        } else {
            break;
        }
    }
    while pattern.contains("/**/**/") {
        pattern = pattern.replace("/**/**/", "/**/");
    }
    let any_prefix = !pattern.starts_with('/');
    let pattern = pattern.trim_start_matches('/');
    let only_directory = pattern.ends_with('/');
    let pattern = pattern.trim_end_matches('/');

    let mut parts: Vec<String> = Vec::new();
    let mut joined_next = false;
    for element in pattern.split('/') {
        if element == "**" {
            // `a/**/b` matches `a/b` too: join the elements around it.
            let previous = parts.pop().unwrap_or_default();
            parts.push(format!("{previous}(?:\n|\n(?s:.*)\n)?"));
            joined_next = true;
            continue;
        }
        let element = glob_regex(element);
        if joined_next {
            if let Some(previous) = parts.last_mut() {
                previous.push_str(&element);
            }
            joined_next = false;
        } else {
            parts.push(element);
        }
    }
    let mut regex = parts.join("\n");
    regex = if any_prefix {
        format!("(?s:.*)^{regex}")
    } else {
        format!("\\A{regex}")
    };
    if only_directory {
        regex.push_str("[\n/]");
    } else {
        regex.push_str("/?\\z");
    }
    regex
}

/// `fnmatch.translate` for one path element, without its end anchor and with `.` never matching
/// a newline (a path separator).
fn glob_regex(glob: &str) -> String {
    let chars: Vec<char> = glob.chars().collect();
    let mut regex = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        match c {
            '*' => {
                if !regex.ends_with(".*") {
                    regex.push_str(".*");
                }
            }
            '?' => regex.push('.'),
            '[' => {
                let mut j = i;
                if j < chars.len() && chars[j] == '!' {
                    j += 1;
                }
                if j < chars.len() && chars[j] == ']' {
                    j += 1;
                }
                while j < chars.len() && chars[j] != ']' {
                    j += 1;
                }
                if j >= chars.len() {
                    regex.push_str("\\[");
                    continue;
                }
                let stuff: String = chars[i..j].iter().collect();
                i = j + 1;
                let (negated, stuff) = match stuff.strip_prefix('!') {
                    Some(rest) => (true, rest.to_string()),
                    None => (false, stuff),
                };
                let mut class = String::new();
                for c in stuff.chars() {
                    if matches!(c, '\\' | '&' | '~' | '|' | '[' | ']' | '^') {
                        class.push('\\');
                    }
                    class.push(c);
                }
                if class.is_empty() {
                    // An empty range never matches.
                    regex.push_str(r"\b\B");
                } else {
                    regex.push('[');
                    if negated {
                        regex.push('^');
                    }
                    regex.push_str(&class);
                    regex.push(']');
                }
            }
            c => regex.push_str(&regex::escape(&c.to_string())),
        }
    }
    regex
}

#[cfg(test)]
mod tests {
    use super::{BuildPaths, PathPatterns};

    /// The cases of Blender's `bl_pkg/tests/test_path_pattern_match.py`.
    fn check(patterns: &[&str], cases: &[(bool, &str)]) {
        let patterns = PathPatterns::new(patterns);
        for (expected, path) in cases {
            assert_eq!(patterns.matches(path), *expected, "{path}");
        }
    }

    #[test]
    fn directory() {
        check(
            &["__pycache__/"],
            &[
                (true, "__pycache__/"),
                (true, "a/__pycache__/"),
                (true, "a/__pycache__/any"),
                (false, "__pycache__"),
                (false, "__pycache_/"),
                (false, "__pycache___/"),
                (false, "___pycache__/"),
                (false, "_pycache__/"),
                (false, "a/__pycache_/"),
                (false, "a/__pycache___/"),
                (false, "a/___pycache__/"),
                (false, "a/_pycache__/"),
            ],
        );
    }

    #[test]
    fn file_extension() {
        check(
            &["*.pyc"],
            &[
                (true, ".pyc"),
                (true, "a.pyc"),
                (true, "a/.pyc"),
                (true, "a/a.pyc"),
                (false, ".pycx"),
                (false, "a.pycx"),
                (false, ".pyc/x"),
                (false, "a.pyc/x"),
                (false, "a/.pycx"),
                (false, "a/a.pycx"),
                (false, "a/.pyc/x"),
                (false, "a/a.pyc/x"),
            ],
        );
    }

    #[test]
    fn double_star() {
        check(
            &["a/**/b"],
            &[
                (true, "a/x/b"),
                (true, "a/x/y/z/b"),
                (true, "a/b"),
                (false, "a_/x/b"),
                (false, "a_/x/y/z/b"),
                (false, "a_/b"),
                (false, "a/x/_b"),
                (false, "a/x/y/z/_b"),
                (false, "a/_b"),
            ],
        );
        check(
            &["a/**/b/"],
            &[(true, "a/x/b/"), (true, "a/x/y/z/b/"), (true, "a/b/")],
        );
    }

    #[test]
    fn root() {
        check(
            &["/build"],
            &[
                (true, "build/"),
                (true, "build"),
                (false, "a/build/"),
                (false, "a/build"),
                (false, "build_/"),
                (false, "build_"),
            ],
        );
        check(
            &["/a/build.txt"],
            &[(true, "a/build.txt"), (false, "b/a/build.txt")],
        );
        check(
            &["/test/*.txt"],
            &[
                (true, "test/a.txt"),
                (false, "test/b/c.txt"),
                (false, "b/test/c.txt"),
            ],
        );
    }

    #[test]
    fn negate() {
        check(
            &["data.*", "!data.csv"],
            &[(true, "test/data.txt"), (false, "test/data.csv")],
        );
        check(
            &["data.*", "!/test/data.csv"],
            &[
                (true, "other/data.csv"),
                (true, "other/data.txt"),
                (false, "test/data.csv"),
            ],
        );
    }

    #[test]
    fn character_class() {
        check(
            &["*.blend[1-9]", "check_[!x]*.py"],
            &[
                (true, "a.blend1"),
                (false, "a.blend"),
                (true, "check_a.py"),
                (false, "check_x.py"),
            ],
        );
    }

    #[test]
    fn build_tables() {
        let table = |source: &str| source.parse::<toml::Table>().unwrap();
        let no_table = BuildPaths::from_table(None);
        assert!(no_table.ships_file("ops.py"));
        assert!(!no_table.ships_file(".hidden.py"));
        assert!(!no_table.enters_folder("__pycache__"));

        let excluded = table(r#"paths_exclude_pattern = ["check_*.py", "tests/"]"#);
        let excluded = BuildPaths::from_table(Some(&excluded));
        assert!(excluded.ships_file("ops.py"));
        assert!(!excluded.ships_file("check_addon.py"));
        assert!(!excluded.ships_file("sub/check_addon.py"));
        assert!(!excluded.enters_folder("tests"));
        assert!(excluded.enters_folder("sub"));
        // `.*` is a default only without a `[build]` table.
        assert!(excluded.ships_file(".hidden.py"));

        let listed = table(r#"paths = ["__init__.py", "./sub//ops.py", "data"]"#);
        let listed = BuildPaths::from_table(Some(&listed));
        assert!(listed.ships_file("__init__.py"));
        assert!(listed.ships_file("sub/ops.py"));
        assert!(!listed.ships_file("check_addon.py"));
        assert!(!listed.ships_file("data/module.py"));

        let both = table(
            r#"paths = ["a.py"]
paths_exclude_pattern = ["b.py"]"#,
        );
        assert_eq!(BuildPaths::from_table(Some(&both)), BuildPaths::All);
        let neither = table("");
        let neither = BuildPaths::from_table(Some(&neither));
        assert!(!neither.ships_file(".hidden.py"));
        assert!(neither.ships_file("check_addon.py"));
    }
}

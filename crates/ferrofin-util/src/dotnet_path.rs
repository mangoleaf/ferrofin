//! Port of `System.IO.Path.GetDirectoryName` as .NET 10, the runtime Jellyfin
//! 12.4 targets, has it (`Path.cs`, `PathInternal*.cs` in dotnet/runtime).
//!
//! `std::path::Path::parent` is not it: it ignores a trailing separator
//! (`/a/b/` → `/a`, where .NET answers `/a/b`), answers `""` where .NET
//! answers `null` for the root, and does not collapse repeated separators.
//! .NET's rules are the host's, picked when the runtime is built: on Linux
//! and macOS (`PathInternal.Unix.cs`) only `/` separates and the root is a
//! leading `/`; on Windows (`PathInternal.Windows.cs`) `\` and `/` both
//! separate, and a root is a drive (`C:`, `C:\`), a UNC share
//! (`\\server\share`), a device path (`\\?\C:\`) or a leading separator. Both
//! are ported, so either can be tested on any host.
//!
//! Every byte the rules compare is ASCII, so the byte offsets used here fall
//! on the characters .NET's UTF-16 offsets do.

/// Which platform's `System.IO.Path` rules apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathRules {
    /// `PathInternal.Unix.cs`: `/` separates, a leading `/` is the root.
    Unix,
    /// `PathInternal.Windows.cs`: `\` and `/` separate; drive, UNC and device
    /// roots.
    Windows,
}

impl PathRules {
    /// The rules of the platform this binary is built for, as .NET's are.
    pub const HOST: Self = if cfg!(windows) {
        Self::Windows
    } else {
        Self::Unix
    };

    /// `PathInternal.IsDirectorySeparator`.
    fn is_separator(self, c: char) -> bool {
        c == '/' || (self == Self::Windows && c == '\\')
    }

    /// `PathInternal.DirectorySeparatorChar`.
    fn separator(self) -> char {
        match self {
            Self::Unix => '/',
            Self::Windows => '\\',
        }
    }

    /// `PathInternal.IsEffectivelyEmpty`: empty, and on Windows also nothing
    /// but spaces (which Win32 drops).
    fn is_effectively_empty(self, path: &str) -> bool {
        path.is_empty() || (self == Self::Windows && path.bytes().all(|c| c == b' '))
    }

    /// `PathInternal.GetRootLength`, in bytes.
    fn root_length(self, path: &str) -> usize {
        let bytes = path.as_bytes();
        let len = bytes.len();
        let separator_at = |i: usize| self.is_separator(char::from(bytes[i]));
        if self == Self::Unix {
            return usize::from(len > 0 && separator_at(0));
        }

        // `IsExtended`: `\\?\` or `\??\`, back slashes only.
        let extended = len >= 4
            && bytes[0] == b'\\'
            && (bytes[1] == b'\\' || bytes[1] == b'?')
            && bytes[2] == b'?'
            && bytes[3] == b'\\';
        // `IsDevice`: also `\\.\`, and either separator.
        let device = extended
            || (len >= 4
                && separator_at(0)
                && separator_at(1)
                && (bytes[2] == b'.' || bytes[2] == b'?')
                && separator_at(3));
        // `IsDeviceUNC`: `\\?\UNC\`, `\\.\UNC\`.
        let device_unc = device && len >= 8 && separator_at(7) && bytes[4..7] == *b"UNC";

        if (!device || device_unc) && len > 0 && separator_at(0) {
            if device_unc || (len > 1 && separator_at(1)) {
                // UNC: past the prefix, then past `server\share`, stopping
                // at the second separator.
                let mut i = if device_unc { 8 } else { 2 };
                let mut separators = 0;
                while i < len {
                    if separator_at(i) {
                        separators += 1;
                        if separators == 2 {
                            break;
                        }
                    }
                    i += 1;
                }
                i
            } else {
                // Rooted on the current drive (`\foo`).
                1
            }
        } else if device {
            // `\\?\C:\`, `\\.\pipe\`: the segment after the prefix, and its
            // separator once the segment is not empty.
            let mut i = 4;
            while i < len && !separator_at(i) {
                i += 1;
            }
            if i < len && i > 4 && separator_at(i) {
                i += 1;
            }
            i
        } else if len >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
            // `IsValidDriveChar` is an ASCII letter. `C:`, or `C:\`.
            if len > 2 && separator_at(2) { 3 } else { 2 }
        } else {
            0
        }
    }

    /// `PathInternal.NormalizeDirectorySeparators`: every run of separators
    /// becomes one primary separator. On Windows a leading separator is kept
    /// apart from the run after it, so `\\server` keeps both.
    fn normalize_separators(self, path: &str) -> String {
        let mut normalized = String::with_capacity(path.len());
        let mut chars = path.chars().peekable();
        if self == Self::Windows && chars.next_if(|&c| self.is_separator(c)).is_some() {
            normalized.push(self.separator());
        }
        while let Some(c) = chars.next() {
            if !self.is_separator(c) {
                normalized.push(c);
            } else if !chars.peek().is_some_and(|&next| self.is_separator(next)) {
                normalized.push(self.separator());
            }
        }
        normalized
    }
}

/// Port of `Path.GetDirectoryName(string)`: `path` up to its last separator,
/// with the separators before it dropped and the rest normalized (runs
/// collapsed, and on Windows `/` written `\`).
///
/// `None` (.NET's `null`) for an empty path, a path that is only its root
/// (`/`, `C:\`, `\\server\share`), and on Windows a path of spaces. `Some("")`
/// for a path with no directory (`file.txt`, `..`).
#[must_use]
pub fn get_directory_name(path: &str, rules: PathRules) -> Option<String> {
    if rules.is_effectively_empty(path) {
        return None;
    }
    // `GetDirectoryNameOffset`.
    let root = rules.root_length(path);
    let bytes = path.as_bytes();
    let mut end = bytes.len();
    if end <= root {
        return None;
    }
    while end > root {
        end -= 1;
        if rules.is_separator(char::from(bytes[end])) {
            break;
        }
    }
    // The separators before it too (`C:\foo\\bar`).
    while end > root && rules.is_separator(char::from(bytes[end - 1])) {
        end -= 1;
    }
    Some(rules.normalize_separators(&path[..end]))
}

#[cfg(test)]
mod tests {
    use super::{PathRules, get_directory_name};
    use rstest::rstest;

    /// `PathTestsBase.TestData_GetDirectoryName` with `/` for the Unix
    /// separators, and `PathTests.GetDirectoryName_EmptyReturnsNull`.
    #[rstest]
    #[case(".", Some(""))]
    #[case("..", Some(""))]
    #[case("baz", Some(""))]
    #[case("dir/baz", Some("dir"))]
    #[case("dir.foo/baz.txt", Some("dir.foo"))]
    #[case("dir/baz/bar", Some("dir/baz"))]
    #[case("../../files.txt", Some("../.."))]
    #[case("/foo", Some("/"))]
    #[case("/", None)]
    #[case("", None)]
    fn unix_directory_names(#[case] path: &str, #[case] expected: Option<&str>) {
        assert_eq!(
            get_directory_name(path, PathRules::Unix).as_deref(),
            expected
        );
    }

    /// The same data with `\` for the Windows separators (and `/`, the
    /// alternate one, where the C# writes `AltDirectorySeparatorChar`), then
    /// `TestData_GetDirectoryName_Windows`, `GetDirectoryName_DevicePath` and
    /// `GetDirectoryName_SkipSpaces`.
    #[rstest]
    #[case(".", Some(""))]
    #[case("..", Some(""))]
    #[case("baz", Some(""))]
    #[case(r"dir\baz", Some("dir"))]
    #[case("dir.foo/baz.txt", Some("dir.foo"))]
    #[case(r"dir\baz\bar", Some(r"dir\baz"))]
    #[case(r"..\..\files.txt", Some(r"..\.."))]
    #[case(r"\foo", Some(r"\"))]
    #[case(r"\", None)]
    #[case("", None)]
    #[case(r"C:\", None)]
    #[case("C:/", None)]
    #[case("C:", None)]
    #[case(r"dir\\baz", Some("dir"))]
    #[case("dir//baz", Some("dir"))]
    #[case(r"C:\foo", Some(r"C:\"))]
    #[case("C:foo", Some("C:"))]
    #[case(r"\\?\C:\foo", Some(r"\\?\C:\"))]
    #[case(r" C:\dir/baz", Some(r" C:\dir"))]
    fn windows_directory_names(#[case] path: &str, #[case] expected: Option<&str>) {
        assert_eq!(
            get_directory_name(path, PathRules::Windows).as_deref(),
            expected
        );
    }

    /// `PathTests.GetDirectoryName_Spaces`: Win32 drops spaces, so on Windows
    /// they are no path at all.
    #[rstest]
    #[case(" ")]
    #[case("   ")]
    fn spaces_are_empty_only_on_windows(#[case] path: &str) {
        assert_eq!(
            get_directory_name(path, PathRules::Unix).as_deref(),
            Some("")
        );
        assert_eq!(get_directory_name(path, PathRules::Windows), None);
    }

    /// `TestData_GetPathRoot_Windows`, `_Unc` and `_DevicePaths`: the root a
    /// path keeps is what `GetPathRoot` answers (its prefix of
    /// `GetRootLength`, normalized), and a path that is only its root has no
    /// directory.
    #[rstest]
    #[case("C:", "C:")]
    #[case(r"C:\", r"C:\")]
    #[case(r"C:\\", r"C:\")]
    #[case(r"C:\foo1", r"C:\")]
    #[case(r"C:\\foo2", r"C:\")]
    #[case(r"\\test\unc\path\to\something", r"\\test\unc")]
    #[case(r"\\a\b\c\d\e", r"\\a\b")]
    #[case(r"\\a\b\", r"\\a\b")]
    #[case(r"\\a\b", r"\\a\b")]
    #[case(r"\\test\unc", r"\\test\unc")]
    #[case(r"\\?\UNC\test\unc\path\to\something", r"\\?\UNC\test\unc")]
    #[case(r"\\?\UNC\test\unc", r"\\?\UNC\test\unc")]
    #[case(r"\\?\UNC\a\b1", r"\\?\UNC\a\b1")]
    #[case(r"\\?\UNC\a\b2\", r"\\?\UNC\a\b2")]
    #[case(r"\\?\C:\foo\bar.txt", r"\\?\C:\")]
    fn windows_roots(#[case] path: &str, #[case] root: &str) {
        let rules = PathRules::Windows;
        let length = rules.root_length(path);
        assert_eq!(rules.normalize_separators(&path[..length]), root);
        assert_eq!(get_directory_name(&path[..length], rules), None);
    }

    /// The cases `GET /Environment/ParentPath` answers differently from
    /// `Path::parent`: a trailing separator, repeated separators, the root,
    /// a UNC path on Linux (no separator there), and characters past ASCII.
    #[rstest]
    #[case("/a/b/", PathRules::Unix, Some("/a/b"))]
    #[case("/a//b//c", PathRules::Unix, Some("/a/b"))]
    #[case("//a", PathRules::Unix, Some("/"))]
    #[case(r"\\server\share\x", PathRules::Unix, Some(""))]
    #[case("/médias/été/x", PathRules::Unix, Some("/médias/été"))]
    #[case(r"C:\a\b\", PathRules::Windows, Some(r"C:\a\b"))]
    #[case("C:/a//b/c", PathRules::Windows, Some(r"C:\a\b"))]
    #[case(r"\\server\share\x", PathRules::Windows, Some(r"\\server\share"))]
    #[case(r"\\server\share", PathRules::Windows, None)]
    #[case(r"\\sérver\shäre\x", PathRules::Windows, Some(r"\\sérver\shäre"))]
    fn parent_path_cases(
        #[case] path: &str,
        #[case] rules: PathRules,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(get_directory_name(path, rules).as_deref(), expected);
    }
}

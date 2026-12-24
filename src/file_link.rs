use crate::dlm_error::DlmError;
use percent_encoding::percent_decode_str;

/// Base names Windows reserves for legacy device files; we suffix `_` to dodge
/// them. Matched case-insensitively against the part of the name before the
/// first `.`, since Windows reserves them whatever the extension (`CON.txt`,
/// `nul.tar.gz`).
const FORBIDDEN_WINDOWS_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Extensions of server-side scripts. A URL ending in one names the page that
/// produces the download (`get.php?id=1`), not the file itself, so it is not
/// trusted as a file name: dlm asks the server for the real one, and keeps
/// the query in the fallback name so `?id=1` and `?id=2` do not collide.
const PAGE_EXTENSIONS: &[&str] = &["php", "asp", "aspx", "jsp", "jspx", "cgi", "pl", "cfm"];

/// Whether `name` ends in an extension that identifies a file - not a
/// server-side script, see [`PAGE_EXTENSIONS`].
fn has_file_extension(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| {
        !ext.is_empty() && !PAGE_EXTENSIONS.iter().any(|p| p.eq_ignore_ascii_case(ext))
    })
}

/// Suffix of the file a download is written to until it completes.
pub const PART_SUFFIX: &str = ".part";

/// Most filesystems (ext4, NTFS, APFS) reject single path components longer
/// than this.
const MAX_COMPONENT_BYTES: usize = 255;

/// Cap on filename byte length. Leaves room for [`PART_SUFFIX`], so the
/// in-progress `<name>.part` file fits the filesystem limit as well.
const MAX_FILENAME_BYTES: usize = MAX_COMPONENT_BYTES - PART_SUFFIX.len();

/// Longest extension (dot included) preserved when a name is truncated.
/// Anything longer is more likely part of the name than a real extension.
const MAX_KEPT_EXTENSION_BYTES: usize = 16;

/// Returns a filename that is safe to use on Windows, Linux, and macOS.
///
/// - Replaces `/ \ : * ? " < > | ^` with `_` (forbidden on Windows; `/` and
///   `:` also break paths on Unix-likes).
/// - Replaces ASCII control characters with `_`.
/// - Trims trailing dots and whitespace (Windows rejects either).
/// - Trims leading whitespace, but keeps leading dots so hidden files like
///   `.gitignore` survive.
/// - Suffixes Windows reserved device names (CON, PRN, AUX, NUL, COM1-9,
///   LPT1-9) with `_`, with or without an extension (`CON.txt` → `CON_.txt`).
/// - Truncates to 250 bytes at a UTF-8 char boundary, leaving room for the
///   `.part` suffix. A short extension is kept, the stem is cut instead.
///
/// Does not strip path components — callers handling header-supplied names
/// must run `Path::new(input).file_name()` first to defeat `../`-style
/// traversal.
pub fn cleanup_filename(input: &str) -> String {
    let mut result: String = input
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '^' => '_',
            c if c.is_control() => '_',
            _ => c,
        })
        .collect();

    let trimmed_end = result.trim_end_matches(|c: char| c.is_whitespace() || c == '.');
    let trimmed = trimmed_end.trim_start_matches(char::is_whitespace);
    result = trimmed.to_string();

    // Windows ignores trailing spaces before the extension, so `CON .txt` is
    // reserved too - compare the stem with those trimmed.
    let stem_end = result.find('.').unwrap_or(result.len());
    let stem = result[..stem_end].trim_end();
    if FORBIDDEN_WINDOWS_NAMES
        .iter()
        .any(|name| name.eq_ignore_ascii_case(stem))
    {
        result.insert(stem.len(), '_');
    }

    if result.len() > MAX_FILENAME_BYTES {
        result = truncate_keeping_extension(&result);
    }

    result
}

/// Cut `name` down to [`MAX_FILENAME_BYTES`] at a UTF-8 char boundary,
/// shortening the stem so a short extension survives (`<long>.iso` stays an
/// `.iso`).
fn truncate_keeping_extension(name: &str) -> String {
    let extension = name
        .rfind('.')
        .filter(|&i| i > 0 && name.len() - i <= MAX_KEPT_EXTENSION_BYTES)
        .map_or("", |i| &name[i..]);
    let mut end = MAX_FILENAME_BYTES - extension.len();
    while end > 0 && !name.is_char_boundary(end) {
        end -= 1;
    }
    let stem = &name[..end];
    if extension.is_empty() {
        // the cut may land on a dot or a space, which Windows rejects at the end
        stem.trim_end_matches(|c: char| c.is_whitespace() || c == '.')
            .to_string()
    } else {
        format!("{stem}{extension}")
    }
}

/// The link on a line of the input file, `None` for blank and comment lines.
///
/// Some Windows editors start a file with a byte order mark, which is not
/// whitespace to `trim` and would end up in the first link.
pub fn link_on_line(line: &str) -> Option<&str> {
    let link = line.trim_start_matches('\u{feff}').trim();
    (!link.is_empty() && !link.starts_with('#')).then_some(link)
}

/// The name derived from a URL, sanitized, and how far it can be trusted.
#[derive(Debug, PartialEq, Eq)]
pub enum FileName {
    /// The URL names the file itself (`/files/a.zip`).
    Known(String),
    /// The URL does not carry a file name (no extension, a script page like
    /// `get.php`, or no path at all). The server is asked for the real one,
    /// and this is only used when it has none to give.
    Placeholder(String),
}

#[derive(Debug)]
pub struct FileLink {
    pub url: String,
    pub name: FileName,
}

impl FileLink {
    pub fn new(url: &str) -> Result<Self, DlmError> {
        let trimmed = url.trim();
        let invalid = |reason: String| DlmError::InvalidUrl {
            url: trimmed.to_string(),
            reason,
        };
        if !trimmed.contains("://") {
            return Err(invalid("it must start with http:// or https://".into()));
        }
        let parsed = reqwest::Url::parse(trimmed).map_err(|e| invalid(e.to_string()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(invalid(format!(
                "unsupported scheme '{}', it must be http or https",
                parsed.scheme()
            )));
        }
        let name = FileName::from_url(&parsed).ok_or_else(|| DlmError::NoFileName {
            url: trimmed.to_string(),
        })?;
        Ok(Self {
            url: trimmed.to_string(),
            name,
        })
    }
}

impl FileName {
    /// `None` when the URL has neither a path nor a query to name a file
    /// after, or when nothing usable is left of them once sanitized.
    pub fn from_url(url: &reqwest::Url) -> Option<Self> {
        // `path_segments` keeps segments percent-encoded; we decode after the
        // split so a literal '%2F' inside a segment is not mistaken for a
        // path separator. Query and fragment are already separated by the
        // parser, so we don't need to strip them ourselves.
        let path_part = url
            .path_segments()
            .and_then(|mut s| s.next_back())
            .filter(|s| !s.is_empty())
            .map(|s| percent_decode_str(s).decode_utf8_lossy());
        let query = url
            .query()
            .filter(|q| !q.is_empty())
            .map(|q| percent_decode_str(q).decode_utf8_lossy());

        // When the path yields a name with a file extension we drop the
        // query — it's noise that doesn't help disambiguate. Otherwise the
        // name keeps the query, so URLs that differ only in their parameters
        // don't collide on the same placeholder filename.
        match (path_part, query) {
            (Some(p), _) if has_file_extension(&p) => {
                let name = non_empty(cleanup_filename(&p))?;
                // sanitizing may have cost the name its extension (`a. `)
                Some(if has_file_extension(&name) {
                    Self::Known(name)
                } else {
                    Self::Placeholder(name)
                })
            }
            (Some(p), Some(q)) => Self::placeholder(&format!("{p}?{q}")),
            (Some(name), None) | (None, Some(name)) => Self::placeholder(&name),
            (None, None) => None,
        }
    }

    fn placeholder(raw_name: &str) -> Option<Self> {
        non_empty(cleanup_filename(raw_name)).map(Self::Placeholder)
    }
}

fn non_empty(name: String) -> Option<String> {
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod file_link_tests {
    use crate::file_link::*;

    fn name_of(url: &str) -> FileName {
        let link = FileLink::new(url).unwrap();
        assert_eq!(link.url, url);
        link.name
    }

    fn known(name: &str) -> FileName {
        FileName::Known(name.to_string())
    }

    fn placeholder(name: &str) -> FileName {
        FileName::Placeholder(name.to_string())
    }

    #[test]
    fn blank_and_comment_lines_hold_no_link() {
        for line in [
            "",
            "  \t",
            "# comment",
            "  # comment",
            "\u{feff}",
            "\u{feff}# x",
        ] {
            assert_eq!(link_on_line(line), None, "{line:?}");
        }
    }

    #[test]
    fn links_are_trimmed_and_lose_a_byte_order_mark() {
        for line in ["http://a/b", "  http://a/b \r", "\u{feff}http://a/b"] {
            assert_eq!(link_on_line(line), Some("http://a/b"), "{line:?}");
        }
    }

    #[test]
    fn no_empty_string() {
        assert!(matches!(
            FileLink::new(""),
            Err(DlmError::InvalidUrl { url, .. }) if url.is_empty()
        ));
    }

    #[test]
    fn surrounding_whitespace_is_dropped() {
        let fl = FileLink::new("  https://example.com/a.txt ").unwrap();
        assert_eq!(fl.url, "https://example.com/a.txt");
    }

    #[test]
    fn happy_case() {
        assert_eq!(
            name_of("https://www.google.com/area51.txt"),
            known("area51.txt")
        );
    }

    #[test]
    fn trailing_slash() {
        assert!(matches!(
            FileLink::new("https://www.google.com/area51/"),
            Err(DlmError::NoFileName { url }) if url == "https://www.google.com/area51/"
        ));
    }

    #[test]
    fn no_extension() {
        assert_eq!(
            name_of("https://www.google.com/area51"),
            placeholder("area51")
        );
    }

    #[test]
    fn no_extension_query_string_kept() {
        // No extension on the path → the query is preserved (sanitized) so
        // URLs that share a path stem but differ in their parameters don't
        // collide on the same placeholder filename.
        assert_eq!(
            name_of("https://oeis.org/search?q=id:A000001&fmt=json"),
            placeholder("search_q=id_A000001&fmt=json")
        );
    }

    #[test]
    fn no_extension_query_string_disambiguates() {
        // Two URLs that share a path stem and differ only in their query
        // parameters must produce different placeholder filenames. Otherwise
        // the downloader's "skip if final exists" check silently turns the
        // second download into a no-op against the first URL's content when
        // neither URL serves a Content-Disposition header or redirect.
        assert_ne!(
            name_of("https://api.example.com/get?id=1"),
            name_of("https://api.example.com/get?id=2"),
            "URLs differing only in query params must not collide on the placeholder filename"
        );
    }

    /// A script page names the producer of the download, not the file, so
    /// URLs differing only in their query must not collide, and the name is
    /// a placeholder the server's Content-Disposition can replace.
    #[test]
    fn script_page_urls_are_placeholders_keeping_their_query() {
        assert_eq!(
            name_of("https://example.com/get.php?id=1"),
            placeholder("get.php_id=1")
        );
        assert_eq!(
            name_of("https://example.com/get.php?id=2"),
            placeholder("get.php_id=2")
        );
        assert_eq!(
            name_of("https://example.com/download.ASPX"),
            placeholder("download.ASPX")
        );
    }

    /// Dots in the query of a placeholder name are not an extension.
    #[test]
    fn dots_in_a_placeholder_query_are_not_an_extension() {
        assert_eq!(
            name_of("https://example.com/latest?version=1.2"),
            placeholder("latest_version=1.2")
        );
    }

    /// `a. ` has an extension only until its trailing space and dot go.
    #[test]
    fn extension_lost_to_the_cleanup_leaves_a_placeholder() {
        assert_eq!(name_of("https://example.com/a.%20"), placeholder("a"));
    }

    #[test]
    fn extract_extension_with_query_param() {
        assert_eq!(
            name_of("https://releases.ubuntu.com/21.10/ubuntu-21.10-desktop-amd64.iso?id=123"),
            known("ubuntu-21.10-desktop-amd64.iso")
        );
    }

    #[test]
    fn extract_extension_with_query_param_bis() {
        assert_eq!(
            name_of(
                "https://atom-installer.github.com/v1.58.0/atom-amd64.deb?s=1627025597&ext=.deb"
            ),
            known("atom-amd64.deb")
        );
    }

    #[test]
    fn extract_extension_with_parts() {
        // each part keeps its own name, and so its own `.part` file
        assert_eq!(
            name_of("https://www.google.com/area51/alien-archive.tar.00"),
            known("alien-archive.tar.00")
        );
    }

    #[test]
    fn percent_encoded_space_in_filename() {
        assert_eq!(
            name_of("https://example.com/path/My%20Report.pdf"),
            known("My Report.pdf")
        );
    }

    #[test]
    fn encoded_slash_in_segment_is_not_a_separator() {
        // %2F is a literal '/' inside a single path segment — must not split on
        // it. It is sanitized to '_' so the name remains usable on disk.
        assert_eq!(
            name_of("https://example.com/files/My%2FReport.pdf"),
            known("My_Report.pdf")
        );
    }

    #[test]
    fn empty_path_falls_back_to_query() {
        // No usable path segment — the query is used as a placeholder name.
        // The real filename comes from Content-Disposition or the redirect.
        assert_eq!(
            name_of("https://download.mozilla.org/?product=firefox-latest-ssl&os=osx&lang=en-US"),
            placeholder("product=firefox-latest-ssl&os=osx&lang=en-US")
        );
    }

    #[test]
    fn empty_path_no_query_errors() {
        // No path and no query — there is nothing to derive a name from.
        assert!(matches!(
            FileLink::new("https://example.com/"),
            Err(DlmError::NoFileName { .. })
        ));
    }

    #[test]
    fn fragment_in_url_is_stripped() {
        assert_eq!(
            name_of("https://example.com/file.bin#section"),
            known("file.bin")
        );
    }

    #[test]
    fn cleanup_replaces_forbidden_chars() {
        assert_eq!(
            cleanup_filename("a:b*c?d|e\"f<g>h^i.txt"),
            "a_b_c_d_e_f_g_h_i.txt"
        );
        assert_eq!(
            cleanup_filename("path/with\\separators.bin"),
            "path_with_separators.bin"
        );
    }

    #[test]
    fn cleanup_replaces_control_chars() {
        assert_eq!(cleanup_filename("a\u{0}b\u{1}c\u{1f}d.txt"), "a_b_c_d.txt");
    }

    #[test]
    fn cleanup_trims_trailing_dots_and_whitespace() {
        assert_eq!(cleanup_filename("file.txt..  "), "file.txt");
        assert_eq!(cleanup_filename("file.txt   "), "file.txt");
        assert_eq!(cleanup_filename("file.txt."), "file.txt");
    }

    #[test]
    fn cleanup_trims_leading_whitespace_only() {
        assert_eq!(cleanup_filename("   file.txt"), "file.txt");
        // Leading dots are kept — they are needed for hidden files on Unix.
        assert_eq!(cleanup_filename(".gitignore"), ".gitignore");
        assert_eq!(cleanup_filename("..hidden.txt"), "..hidden.txt");
    }

    #[test]
    fn cleanup_collapses_to_empty_for_dots_only() {
        assert_eq!(cleanup_filename(".."), "");
        assert_eq!(cleanup_filename("..."), "");
        assert_eq!(cleanup_filename("   "), "");
    }

    #[test]
    fn cleanup_escapes_windows_reserved_names() {
        assert_eq!(cleanup_filename("CON"), "CON_");
        assert_eq!(cleanup_filename("nul"), "nul_");
        assert_eq!(cleanup_filename("LPT3"), "LPT3_");
        assert_eq!(cleanup_filename("aux"), "aux_");
    }

    #[test]
    fn cleanup_escapes_windows_reserved_names_with_extension() {
        assert_eq!(cleanup_filename("CON.txt"), "CON_.txt");
        assert_eq!(cleanup_filename("nul.tar.gz"), "nul_.tar.gz");
        assert_eq!(cleanup_filename("Com1.log"), "Com1_.log");
        assert_eq!(cleanup_filename("CON .txt"), "CON_ .txt");
    }

    #[test]
    fn cleanup_keeps_names_that_only_contain_a_reserved_word() {
        assert_eq!(cleanup_filename("CONFIG.txt"), "CONFIG.txt");
        assert_eq!(cleanup_filename("console.log"), "console.log");
        assert_eq!(cleanup_filename("my.CON.txt"), "my.CON.txt");
        assert_eq!(cleanup_filename(".nul"), ".nul");
    }

    #[test]
    fn reserved_name_with_extension_from_url_is_escaped() {
        assert_eq!(name_of("https://example.com/CON.txt"), known("CON_.txt"));
    }

    #[test]
    fn cleanup_truncates_to_leave_room_for_the_part_suffix() {
        let cleaned = cleanup_filename(&"a".repeat(300));
        assert_eq!(cleaned.len(), 250);
        assert!(cleaned.len() + PART_SUFFIX.len() <= 255);
    }

    #[test]
    fn cleanup_truncation_keeps_a_short_extension() {
        let cleaned = cleanup_filename(&format!("{}.iso", "a".repeat(300)));
        assert_eq!(cleaned.len(), 250);
        assert!(cleaned.ends_with("aaa.iso"), "{cleaned}");
    }

    #[test]
    fn cleanup_truncation_does_not_keep_an_overlong_extension() {
        let cleaned = cleanup_filename(&format!("{}.{}", "a".repeat(300), "b".repeat(50)));
        assert_eq!(cleaned, "a".repeat(250));
    }

    #[test]
    fn cleanup_truncation_does_not_end_on_a_dot_or_space() {
        // cut at 250 lands right after "x. " - trimmed back to the "x"
        let name = format!("{}x. {}", "a".repeat(247), "b".repeat(100));
        assert_eq!(cleanup_filename(&name), format!("{}x", "a".repeat(247)));
    }

    #[test]
    fn long_url_name_and_its_part_file_fit_the_filesystem_limit() {
        let url = format!("https://example.com/{}.bin", "a".repeat(300));
        let FileName::Known(name) = name_of(&url) else {
            panic!("the URL carries a file name");
        };
        assert!(name.ends_with(".bin"), "{name}");
        assert!(name.len() + PART_SUFFIX.len() <= 255, "{}", name.len());
    }

    #[test]
    fn cleanup_truncates_at_utf8_char_boundary() {
        // Each 'ä' is 2 bytes; 200 of them = 400 bytes, well over 250.
        let cleaned = cleanup_filename(&"ä".repeat(200));
        assert!(cleaned.len() <= 250);
        // String::truncate panics on a non-boundary, so this implicitly
        // confirms we landed on one — assert it explicitly anyway.
        assert!(cleaned.is_char_boundary(cleaned.len()));
    }

    #[test]
    fn new_errors_when_segment_collapses_to_empty() {
        // Last segment "..." is not a special path component so the URL
        // parser keeps it as-is, but cleanup trims trailing dots and the
        // result is empty.
        assert!(matches!(
            FileLink::new("https://example.com/files/..."),
            Err(DlmError::NoFileName { .. })
        ));
    }

    #[test]
    fn new_explains_what_is_wrong_with_the_url() {
        for (url, expected) in [
            ("example.com/a.zip", "must start with http://"),
            ("localhost:8080/a.zip", "must start with http://"),
            ("ftp://example.com/a.zip", "unsupported scheme 'ftp'"),
            ("http://exa mple.com/a.zip", "invalid international domain"),
        ] {
            let message = FileLink::new(url).unwrap_err().to_string();
            assert!(
                message.contains(url) && message.contains(expected),
                "{message}"
            );
        }
    }

    #[test]
    fn new_errors_on_unparseable_url() {
        assert!(matches!(
            FileLink::new("not-a-url"),
            Err(DlmError::InvalidUrl { url, .. }) if url == "not-a-url"
        ));
    }
}

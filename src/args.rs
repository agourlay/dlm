use crate::dlm_error::DlmError::{self, CliArgumentError};
use crate::file_link::link_on_line;
use crate::user_agents::{UserAgent, print_user_agents};
use clap::Parser;
use std::convert::Infallible;
use std::path::{Path, PathBuf};

pub enum Input {
    File(PathBuf),
    Url(String),
}

// Not a doc comment: clap would print it instead of the crate description.
// The doc comments on the fields are their `--help` text.
#[derive(Parser)]
#[command(version, author, about)]
pub struct Arguments {
    /// Direct URL to download
    #[arg(value_name = "URL", conflicts_with = "input_file")]
    url: Option<String>,

    /// Maximum number of concurrent downloads
    // reject 0: no progress bar would ever be available to claim, so every
    // download would block forever.
    #[arg(
        short,
        long = "max-concurrent",
        value_name = "maxConcurrentDownloads",
        default_value_t = 2,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    pub max_concurrent_downloads: u32,

    /// Input file with links
    #[arg(short, long, value_name = "inputFile", value_parser = trimmed_path)]
    input_file: Option<PathBuf>,

    /// Output directory for downloads
    #[arg(short, long, value_name = "outputDir", default_value = ".", value_parser = trimmed_path)]
    pub output_dir: PathBuf,

    /// User-Agent header to use
    #[arg(short, long, value_name = "userAgent")]
    user_agent: Option<String>,

    /// Use a random User-Agent header
    #[arg(long)]
    random_user_agent: bool,

    /// Print the built-in User-Agent pool and exit
    #[arg(long)]
    list_user_agents: bool,

    /// HTTP proxy to use
    #[arg(long, value_name = "proxy")]
    pub proxy: Option<String>,

    /// Number of retries on network error, counted anew when a download progresses
    #[arg(short, long, value_name = "retry", default_value_t = 10)]
    pub retry: u32,

    /// Connection timeout in seconds, also applied to downloads that stall
    // reject 0: a zero Duration makes reqwest's connect/read timeouts fire
    // immediately, breaking every download.
    #[arg(
        long = "connection-timeout",
        value_name = "connectionTimeoutSecs",
        default_value_t = 10,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    pub connection_timeout_secs: u32,

    /// Read timeout in seconds (0 = wait indefinitely, even on stalled downloads)
    // 0 is allowed here (unlike --connection-timeout): it means "wait
    // indefinitely" for a slow server to start responding.
    #[arg(
        long = "read-timeout",
        value_name = "readTimeoutSecs",
        default_value_t = 60
    )]
    pub read_timeout_secs: u32,

    /// Accept invalid TLS certificates
    #[arg(short = 'k', long)]
    pub insecure: bool,

    /// Custom request header (repeatable, format 'Name: Value')
    #[arg(short = 'H', long = "header", value_name = "header", value_parser = parse_header)]
    pub headers: Vec<(String, String)>,

    /// Basic auth credentials in format 'user:password'
    // Kept raw rather than given a value parser: clap quotes a rejected value
    // in its error, which would print the credentials.
    #[arg(long, value_name = "user")]
    user: Option<String>,

    /// Disable coloured output (also honours the NO_COLOR env var)
    #[arg(long)]
    pub no_color: bool,
}

impl Arguments {
    /// Where the links come from: a URL or an existing input file.
    pub fn input(&self) -> Result<Input, DlmError> {
        match (&self.url, &self.input_file) {
            // an empty one is most likely an unset variable in a script
            (Some(url), None) => match link_on_line(url) {
                Some(link) => Ok(Input::Url(link.to_string())),
                None => Err(CliArgumentError {
                    message: format!("'{url}' is not a URL"),
                }),
            },
            (None, Some(file)) if file.is_file() => Ok(Input::File(file.clone())),
            (None, Some(file)) => Err(unusable_path("--input-file", file, "regular file")),
            // clap already rejects having both
            (None, None) | (Some(_), Some(_)) => Err(CliArgumentError {
                message: "provide either a URL or --input-file".to_string(),
            }),
        }
    }

    pub fn user_agent(&self) -> Option<UserAgent> {
        match &self.user_agent {
            Some(user_agent) => Some(UserAgent::CustomUserAgent(user_agent.clone())),
            None => self.random_user_agent.then_some(UserAgent::RandomUserAgent),
        }
    }

    /// The `--user` credentials as `(user, password)`.
    pub fn basic_auth(&self) -> Result<Option<(String, String)>, DlmError> {
        self.user.as_deref().map(parse_basic_auth).transpose()
    }
}

/// The error for a path given to `flag` that is not the `expected` kind.
fn unusable_path(flag: &str, path: &Path, expected: &str) -> DlmError {
    let problem = if path.exists() {
        format!("is not a {expected}")
    } else {
        "does not exist".to_string()
    };
    CliArgumentError {
        message: format!("{flag} '{}' {problem}", path.display()),
    }
}

fn trimmed_path(raw: &str) -> Result<PathBuf, Infallible> {
    Ok(PathBuf::from(raw.trim()))
}

/// Parse a single `Name: Value` header argument.
fn parse_header(raw: &str) -> Result<(String, String), String> {
    let (name, value) = raw.split_once(':').ok_or("expected 'Name: Value'")?;
    let name = name.trim();
    if name.is_empty() {
        return Err("name cannot be empty".to_string());
    }
    Ok((name.to_string(), value.trim().to_string()))
}

/// Parse a `user:password` basic-auth argument. The password may contain colons.
fn parse_basic_auth(raw: &str) -> Result<(String, String), DlmError> {
    let (user, pass) = raw.split_once(':').ok_or_else(|| CliArgumentError {
        message: "invalid '--user', expected 'user:password'".to_string(),
    })?;
    if user.is_empty() {
        return Err(CliArgumentError {
            message: "invalid '--user', user cannot be empty".to_string(),
        });
    }
    Ok((user.to_string(), pass.to_string()))
}

pub fn get_args() -> Result<Arguments, DlmError> {
    let args = Arguments::parse();

    // Print-and-exit flags handled before any URL/input validation,
    // so `dlm --list-user-agents` works without other arguments.
    if args.list_user_agents {
        print_user_agents();
        std::process::exit(0);
    }

    if !args.output_dir.is_dir() {
        return Err(unusable_path("--output-dir", &args.output_dir, "directory"));
    }
    Ok(args)
}

#[cfg(test)]
mod args_tests {
    use super::{Arguments, Input};
    use crate::user_agents::UserAgent;
    use clap::{CommandFactory, Parser};

    #[test]
    fn verify_assert_command() {
        Arguments::command().debug_assert();
    }

    #[test]
    fn verify_help_command() {
        let help = Arguments::command().term_width(80).render_long_help();
        let help_str = format!("{help}");
        let normalize = |s: &str| {
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let actual = normalize(&help_str);

        let expected = normalize(
            r"
    Minimal download manager
    Usage: dlm [OPTIONS] [URL]
    Arguments:
    [URL]
    Direct URL to download
    Options:
    -m, --max-concurrent <maxConcurrentDownloads>
    Maximum number of concurrent downloads
    [default: 2]
    -i, --input-file <inputFile>
    Input file with links
    -o, --output-dir <outputDir>
    Output directory for downloads
    [default: .]
    -u, --user-agent <userAgent>
    User-Agent header to use
    --random-user-agent
    Use a random User-Agent header
    --list-user-agents
    Print the built-in User-Agent pool and exit
    --proxy <proxy>
    HTTP proxy to use
    -r, --retry <retry>
    Number of retries on network error, counted anew when a download progresses
    [default: 10]
    --connection-timeout <connectionTimeoutSecs>
    Connection timeout in seconds, also applied to downloads that stall
    [default: 10]
    --read-timeout <readTimeoutSecs>
    Read timeout in seconds (0 = wait indefinitely, even on stalled downloads)
    [default: 60]
    -k, --insecure
    Accept invalid TLS certificates
    -H, --header <header>
    Custom request header (repeatable, format 'Name: Value')
    --user <user>
    Basic auth credentials in format 'user:password'
    --no-color
    Disable coloured output (also honours the NO_COLOR env var)
    -h, --help
    Print help
    -V, --version
    Print version
    ",
        );
        assert_eq!(actual, expected);
    }

    fn parse(args: &[&str]) -> Arguments {
        Arguments::try_parse_from([&["dlm"], args].concat()).unwrap()
    }

    #[test]
    fn defaults() {
        let args = parse(&["http://example.com/a.bin"]);
        assert_eq!(args.max_concurrent_downloads, 2);
        assert_eq!(args.retry, 10);
        assert_eq!(args.connection_timeout_secs, 10);
        assert_eq!(args.read_timeout_secs, 60);
        assert_eq!(args.output_dir, std::path::Path::new("."));
        assert!(args.user_agent().is_none());
        assert!(args.basic_auth().unwrap().is_none());
        assert!(matches!(args.input(), Ok(Input::Url(url)) if url == "http://example.com/a.bin"));
    }

    #[test]
    fn input_is_required_and_exclusive() {
        assert!(parse(&[]).input().is_err());
        assert!(Arguments::try_parse_from(["dlm", "http://e.com/a", "-i", "links.txt"]).is_err());
    }

    #[test]
    fn user_agent_flags() {
        assert!(matches!(
            parse(&["-u", "me/1.0"]).user_agent(),
            Some(UserAgent::CustomUserAgent(ua)) if ua == "me/1.0"
        ));
        assert!(matches!(
            parse(&["--random-user-agent"]).user_agent(),
            Some(UserAgent::RandomUserAgent)
        ));
    }

    #[test]
    fn headers_accumulate() {
        let args = parse(&["-H", "A: 1", "--header", "B: 2"]);
        let pair = |n: &str, v: &str| (n.to_string(), v.to_string());
        assert_eq!(args.headers, [pair("A", "1"), pair("B", "2")]);
    }

    /// A malformed `--user` must not have its value echoed back.
    #[test]
    fn rejected_credentials_are_not_printed() {
        let err = parse(&["--user", "s3cret"]).basic_auth().unwrap_err();
        assert!(!err.to_string().contains("s3cret"), "{err}");
    }

    #[test]
    fn parse_header_ok() {
        let (n, v) = super::parse_header("Authorization: Bearer xyz").unwrap();
        assert_eq!(n, "Authorization");
        assert_eq!(v, "Bearer xyz");
    }

    #[test]
    fn parse_header_strips_whitespace() {
        let (n, v) = super::parse_header("  X-Trace-Id  :  abc-123  ").unwrap();
        assert_eq!(n, "X-Trace-Id");
        assert_eq!(v, "abc-123");
    }

    #[test]
    fn parse_header_value_with_colons() {
        // Only the first colon is the delimiter — header values may contain colons.
        let (n, v) = super::parse_header("X-Range: bytes=0-100:200").unwrap();
        assert_eq!(n, "X-Range");
        assert_eq!(v, "bytes=0-100:200");
    }

    #[test]
    fn parse_header_no_colon_errors() {
        assert!(super::parse_header("nocolon").is_err());
    }

    #[test]
    fn parse_header_empty_name_errors() {
        assert!(super::parse_header(": value").is_err());
    }

    #[test]
    fn parse_basic_auth_ok() {
        let (u, p) = super::parse_basic_auth("alice:s3cret").unwrap();
        assert_eq!(u, "alice");
        assert_eq!(p, "s3cret");
    }

    #[test]
    fn parse_basic_auth_password_with_colons() {
        let (u, p) = super::parse_basic_auth("alice:foo:bar").unwrap();
        assert_eq!(u, "alice");
        assert_eq!(p, "foo:bar");
    }

    #[test]
    fn parse_basic_auth_empty_user_errors() {
        assert!(super::parse_basic_auth(":pass").is_err());
    }

    #[test]
    fn parse_basic_auth_no_colon_errors() {
        assert!(super::parse_basic_auth("alice").is_err());
    }
}

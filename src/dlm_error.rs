use std::path::PathBuf;
use thiserror::Error;
use tokio::time::error::Elapsed;

#[derive(Error, Debug)]
pub enum DlmError {
    #[error("the input file is empty")]
    EmptyInputFile,
    #[error("connection error - {cause}")]
    ConnectError { cause: String },
    #[error("untrusted TLS certificate - {cause}, use --insecure to accept it anyway")]
    UntrustedCertificate { cause: String },
    #[error("timed out connecting to the server")]
    ConnectionTimeout,
    #[error("timed out waiting for the server to respond")]
    ResponseTimeout,
    #[error("response body error - {cause}")]
    ResponseBodyError { cause: String },
    #[error("timed out waiting for more data, the download stalled")]
    DeadLineElapsedTimeout,
    #[error("incomplete download - expected {expected} bytes, got {actual}")]
    IncompleteDownload { expected: u64, actual: u64 },
    #[error("response status not success - {status_code}")]
    ResponseStatusNotSuccess { status_code: u16 },
    #[error("standard I/O error - {e}")]
    StdIoError { e: std::io::Error },
    #[error("channel error - {e}")]
    ChannelError { e: async_channel::RecvError },
    #[error("CLI argument error - {message}")]
    CliArgumentError { message: String },
    #[error("Program interrupted")]
    ProgramInterrupted,
    #[error("{failed} of {processed} downloads failed")]
    DownloadsFailed { failed: u64, processed: u64 },
    #[error("invalid URL '{url}' - {reason}")]
    InvalidUrl { url: String, reason: String },
    #[error("could not derive a file name from '{url}'")]
    NoFileName { url: String },
    #[error("the file {name} is already being downloaded from {url}")]
    FileNameInUse { name: String, url: String },
    #[error("can't finalize download because the file {} already exists", path.display())]
    DestinationExists { path: PathBuf },
    #[error("HTTP client error - {cause}")]
    HttpClientError { cause: String },
}

impl From<reqwest::Error> for DlmError {
    fn from(e: reqwest::Error) -> Self {
        let cause = root_cause(&e);
        if e.is_timeout() {
            if e.is_connect() {
                Self::ConnectionTimeout
            } else {
                Self::ResponseTimeout
            }
        } else if let Some(cause) = cause.strip_prefix(CERTIFICATE_ERROR_PREFIX) {
            Self::UntrustedCertificate {
                cause: cause.to_string(),
            }
        } else if e.is_connect() || e.is_request() {
            // `is_request` covers a connection lost before the response
            Self::ConnectError { cause }
        } else if e.is_body() || e.is_decode() {
            Self::ResponseBodyError { cause }
        } else {
            Self::HttpClientError { cause }
        }
    }
}

/// How rustls words a rejected server certificate. The error itself is out of
/// reach without depending on the very version of rustls that reqwest uses.
const CERTIFICATE_ERROR_PREFIX: &str = "invalid peer certificate: ";

/// The innermost error of the chain, which says what actually went wrong. The
/// outer ones only name the layers it went through (`client error (Connect)`),
/// and repeat the URL.
pub fn root_cause(e: &dyn std::error::Error) -> String {
    let mut cause = e;
    while let Some(source) = cause.source() {
        cause = source;
    }
    cause.to_string()
}

impl From<std::io::Error> for DlmError {
    fn from(e: std::io::Error) -> Self {
        Self::StdIoError { e }
    }
}

impl From<Elapsed> for DlmError {
    fn from(_: Elapsed) -> Self {
        Self::DeadLineElapsedTimeout
    }
}

impl From<async_channel::RecvError> for DlmError {
    fn from(e: async_channel::RecvError) -> Self {
        Self::ChannelError { e }
    }
}

#[cfg(test)]
mod dlm_error_tests {
    use super::*;

    #[derive(Error, Debug)]
    #[error("outer")]
    struct Outer(#[source] std::io::Error);

    #[test]
    fn root_cause_is_the_innermost_error() {
        assert_eq!(root_cause(&std::io::Error::other("alone")), "alone");
        assert_eq!(root_cause(&Outer(std::io::Error::other("inner"))), "inner");
    }
}

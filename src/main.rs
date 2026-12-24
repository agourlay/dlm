mod args;
mod client;
mod dlm_error;
mod downloader;
mod file_link;
mod headers;
mod link_session;
mod progress_bar_manager;
mod retry;
mod stats;
mod user_agents;
mod utils;

use crate::args::{Input, get_args};
use crate::client::ClientConfig;
use crate::dlm_error::DlmError;
use crate::downloader::{DownloadContext, DownloadOutcome};
use crate::progress_bar_manager::ProgressBarManager;
use crate::retry::{RetryBudget, with_retries};
use crate::stats::RunStats;
use crate::user_agents::UserAgent;
use crate::utils::print_stderr;
use futures_util::stream::StreamExt;
use std::path::Path;
use std::pin::Pin;
use tokio::io::AsyncBufReadExt;
use tokio::{fs as tfs, signal};
use tokio_stream::Stream;
use tokio_stream::wrappers::LinesStream;
use tokio_util::sync::CancellationToken;

// type alias for the URL stream
type LineStream = Pin<Box<dyn Stream<Item = Result<String, std::io::Error>> + Send>>;

#[tokio::main]
async fn main() {
    let result = main_result().await;
    std::process::exit(match result {
        Ok(()) => 0,
        Err(err) => {
            print_stderr(&err.to_string());
            1
        }
    });
}

async fn main_result() -> Result<(), DlmError> {
    // CLI args
    let args = get_args()?;
    let input = args.input()?;
    let basic_auth = args.basic_auth()?;

    // Settled before anything is printed. `console` already turns colours off
    // for a non-terminal and honours NO_COLOR; this is the explicit override
    // for terminals that claim more than they can render.
    if args.no_color {
        console::set_colors_enabled(false);
    }

    // start the clock before any I/O so the reported duration matches what
    // wrapping the command in `time` would show
    let stats = RunStats::new();
    let stats = &stats;

    // setup interruption signal handler
    let token = CancellationToken::new();
    let signal_task_handler = spawn_signal_handler(token.clone());

    let max_concurrent_downloads = args.max_concurrent_downloads;
    let nb_of_lines = match &input {
        Input::File(input_file) => count_non_empty_lines(input_file).await?,
        Input::Url(_) => 1,
    };
    if nb_of_lines == 0 {
        return Err(DlmError::EmptyInputFile);
    }

    // setup progress bar manager
    let pbm = ProgressBarManager::init(max_concurrent_downloads, nb_of_lines).await;
    let pbm = &pbm;

    let stream = build_url_stream(input, pbm, max_concurrent_downloads, nb_of_lines).await?;

    let token = &token;
    // a random agent is drawn here, once for the whole run
    let user_agent = args.user_agent().map(UserAgent::into_header_value);
    let client_config = ClientConfig {
        user_agent: user_agent.as_deref(),
        proxy: args.proxy.as_deref(),
        connection_timeout_secs: args.connection_timeout_secs,
        read_timeout_secs: args.read_timeout_secs,
        insecure: args.insecure,
        basic_auth: basic_auth.as_ref().map(|(u, p)| (u.as_str(), p.as_str())),
        headers: &args.headers,
    };
    let ctx = DownloadContext::new(&client_config, &args.output_dir, pbm, stats)?;
    let ctx = &ctx;

    stream
        .take_until(token.cancelled())
        .for_each_concurrent(max_concurrent_downloads as usize, |line| {
            process_line(line, ctx, token, args.retry)
        })
        .await;

    // stop signal handling
    signal_task_handler.abort();
    let interrupted = token.is_cancelled();

    // An interrupted run gets its report too: the downloads that did finish
    // are worth accounting for, and so are the bytes already on disk for the
    // ones that will be resumed. Every in-flight download has released its
    // progress bar by now - `for_each_concurrent` only resolves once they all
    // returned - so collecting the bars cannot block here.
    pbm.finish_all().await?;
    pbm.print_report(&stats.summary_lines(interrupted));

    if interrupted {
        return Err(DlmError::ProgramInterrupted);
    }

    // A run where some links could not be downloaded is a failed run - callers
    // scripting around dlm should not have to parse the output to notice.
    let failed = stats.failed_count();
    if failed > 0 {
        return Err(DlmError::DownloadsFailed {
            failed,
            processed: stats.processed_count(),
        });
    }
    Ok(())
}

fn spawn_signal_handler(token: CancellationToken) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // first interrupt: graceful shutdown
        signal::ctrl_c()
            .await
            .expect("ctrl-c signal should not fail");
        token.cancel();
        // second interrupt: force exit
        signal::ctrl_c()
            .await
            .expect("ctrl-c signal should not fail");
        print_stderr("Received second interrupt signal - force exiting");
        std::process::exit(1);
    })
}

async fn build_url_stream(
    input: Input,
    pbm: &ProgressBarManager,
    max_concurrent_downloads: u32,
    nb_of_lines: u64,
) -> Result<LineStream, DlmError> {
    match input {
        Input::File(input_file) => {
            pbm.log_above_progress_bars(&format!(
                "Starting dlm with at most {max_concurrent_downloads} concurrent downloads"
            ));
            pbm.log_above_progress_bars(&format!(
                "Found {nb_of_lines} URLs in input file {}",
                input_file.display()
            ));
            let file = tfs::File::open(input_file).await?;
            let file_reader = tokio::io::BufReader::new(file);
            Ok(Box::pin(LinesStream::new(file_reader.lines())))
        }
        Input::Url(url) => {
            pbm.log_above_progress_bars(&format!("Downloading single URL: {url}"));
            Ok(Box::pin(tokio_stream::once(Ok(url))))
        }
    }
}

/// Download the link on one input line and account for its outcome.
async fn process_line(
    line: Result<String, std::io::Error>,
    ctx: &DownloadContext<'_>,
    token: &CancellationToken,
    retry: u32,
) {
    if token.is_cancelled() {
        return;
    }
    let (pbm, stats) = (ctx.pb_manager, ctx.stats);
    let link = match &line {
        Ok(line) => match link_on_line(line) {
            Some(link) => link,
            None => return,
        },
        Err(e) => {
            // a link that could not even be read cannot be downloaded
            stats.record_failed();
            pbm.error_above_progress_bars(&format!("Error with links iterator {e}"));
            pbm.increment_global_progress();
            return;
        }
    };

    // claim a progress bar for the upcoming download
    let dl_pb = pbm.claim_progress_bar().await;

    // polite fixed-then-exponential retries for network errors, raced against
    // ctrl-c so a download sleeping through its backoff (up to minutes) does
    // not hold up the shutdown
    let session = ctx.new_session();
    let mut retries = RetryBudget::new(retry);
    let result = tokio::select! {
        () = token.cancelled() => Err(DlmError::ProgramInterrupted),
        res = with_retries(
            || ctx.download_link(link, &session, &dl_pb),
            |e: &DlmError| {
                let delay = retries.next_delay(e, session.take_progress())?;
                pbm.warn_above_progress_bars(&format!(
                    "Scheduling retry for {link} after error {e}"
                ));
                Some(delay)
            },
        ) => res,
    };

    // reset & release progress bar
    pbm.release_progress_bar(dl_pb).await;

    match result {
        Ok(outcome) => {
            match &outcome {
                DownloadOutcome::Completed(_) => stats.record_completed(),
                DownloadOutcome::Skipped(_) => stats.record_skipped(),
            }
            pbm.log_above_progress_bars(&outcome.into_message());
        }
        // an interrupted download is not a failure, the run is being torn
        // down and already exits non-zero
        Err(DlmError::ProgramInterrupted) => return,
        Err(e) => {
            stats.record_failed();
            pbm.error_above_progress_bars(&format!("Error for {link}: {e}"));
        }
    }
    pbm.increment_global_progress();
}

/// The link on a line of the input file, `None` for blank and comment lines.
///
/// Some Windows editors start a file with a byte order mark, which is not
/// whitespace to `trim` and would end up in the first link.
fn link_on_line(line: &str) -> Option<&str> {
    let link = line.trim_start_matches('\u{feff}').trim();
    (!link.is_empty() && !link.starts_with('#')).then_some(link)
}

async fn count_non_empty_lines(input_file: &Path) -> Result<u64, DlmError> {
    let file = tfs::File::open(input_file).await?;
    let reader = tokio::io::BufReader::new(file);
    let mut lines = reader.lines();
    let mut count = 0;
    while let Some(line) = lines.next_line().await? {
        if link_on_line(&line).is_some() {
            count += 1;
        }
    }
    Ok(count)
}

#[cfg(test)]
mod main_tests {
    use super::link_on_line;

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
}

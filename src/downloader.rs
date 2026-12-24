use indicatif::{HumanBytes, ProgressBar};
use reqwest::header::HeaderValue;
use reqwest::{Response, StatusCode};
use std::cmp::Ordering;
use std::path::Path;
use tokio::fs as tfs;
use tokio::io::AsyncWriteExt;
use tokio::time::{Duration, timeout};

use crate::client::{ClientConfig, HttpClient};
use crate::dlm_error::DlmError;
use crate::file_link::{FileLink, FileName, PART_SUFFIX};
use crate::headers::ResourceMetadata;
use crate::link_session::{InFlightNames, LinkSession};
use crate::progress_bar_manager::ProgressBarManager;
use crate::stats::RunStats;

/// What became of one link, along with the message to log for it.
pub enum DownloadOutcome {
    /// The file was fetched (or a complete `.part` finalized) during this run.
    Completed(String),
    /// The destination file was already there, so nothing was fetched.
    Skipped(String),
}

impl DownloadOutcome {
    pub fn into_message(self) -> String {
        match self {
            Self::Completed(message) | Self::Skipped(message) => message,
        }
    }
}

pub struct DownloadContext<'a> {
    client: HttpClient,
    in_flight: InFlightNames,
    connection_timeout_secs: u32,
    read_timeout_secs: u32,
    output_dir: &'a Path,
    pub pb_manager: &'a ProgressBarManager,
    pub stats: &'a RunStats,
}

impl<'a> DownloadContext<'a> {
    pub fn new(
        client_config: &ClientConfig<'_>,
        output_dir: &'a Path,
        pb_manager: &'a ProgressBarManager,
        stats: &'a RunStats,
    ) -> Result<Self, DlmError> {
        Ok(Self {
            client: HttpClient::new(client_config)?,
            in_flight: InFlightNames::default(),
            connection_timeout_secs: client_config.connection_timeout_secs,
            read_timeout_secs: client_config.read_timeout_secs,
            output_dir,
            pb_manager,
            stats,
        })
    }

    /// Ask the server about the resource: HEAD first, falling back to a ranged
    /// GET for whatever HEAD does not tell.
    async fn fetch_metadata(&self, url: &str) -> Result<ResourceMetadata, DlmError> {
        let head = self.client.head(url).send().await?;
        let head_status = head.status();

        // HEAD failed → derive everything from a ranged GET. Not only for
        // 405: presigned S3/GCS URLs are signed for GET and answer HEAD with
        // 403, and some servers answer it 404 or 501. When the resource is
        // really missing the GET fails too, and its status is the one
        // reported - no warning is logged for a fallback that went nowhere.
        if !head_status.is_success() {
            let probe = ensure_success(self.range_probe(url).await?)?;
            self.pb_manager.warn_above_progress_bars(&format!(
                "HEAD returned {head_status} for {url}, fell back to GET for metadata"
            ));
            return Ok(ResourceMetadata::from_response(&probe));
        }

        let mut metadata = ResourceMetadata::from_response(&head);

        // Trust HEAD on length and range support when it reports a real
        // length. Otherwise probe with a ranged GET - `Content-Length: 0` is a
        // sign HEAD is faked, and a missing one (chunked responses) does not
        // mean the server cannot tell the size of a range or serve one. The
        // name still comes from HEAD.
        if matches!(metadata.content_length, None | Some(0)) {
            let probe = self.range_probe(url).await?;
            if probe.status().is_success() {
                let probed = ResourceMetadata::from_response(&probe);
                metadata.content_length = probed.content_length;
                metadata.supports_range = probed.supports_range;
            } else {
                self.pb_manager.warn_above_progress_bars(&format!(
                    "GET fallback for metadata returned {} for {url}, proceeding without content-length",
                    probe.status()
                ));
                metadata.content_length = None;
                metadata.supports_range = false;
            }
        }

        Ok(metadata)
    }

    /// Single-byte ranged GET used to coax metadata out of servers that don't
    /// answer HEAD properly. Returns the raw response for header inspection.
    async fn range_probe(&self, url: &str) -> Result<Response, DlmError> {
        Ok(self
            .client
            .get(url, Some(HeaderValue::from_static("bytes=0-0")))
            .send()
            .await?)
    }

    /// The state of one link, to pass to each [`Self::download_link`] attempt.
    pub fn new_session(&self) -> LinkSession<'_> {
        LinkSession::new(&self.in_flight)
    }

    /// Download one link. Does not watch for ctrl-c itself: `process_line` races it
    /// against the cancellation token and drops it on interruption.
    pub async fn download_link(
        &self,
        raw_link: &str,
        session: &LinkSession<'_>,
        pb_dl: &ProgressBar,
    ) -> Result<DownloadOutcome, DlmError> {
        let file_link = FileLink::new(raw_link)?;

        // When the filename is fully known from the URL, skip the HEAD request if the file exists
        if let FileName::Known(filename) = &file_link.name {
            let final_file_path = self.output_dir.join(filename);
            if final_file_path.exists() {
                return already_completed_message(&final_file_path, filename).await;
            }
        }

        self.download(file_link, session, pb_dl).await
    }

    async fn download(
        &self,
        file_link: FileLink,
        session: &LinkSession<'_>,
        pb_dl: &ProgressBar,
    ) -> Result<DownloadOutcome, DlmError> {
        let FileLink { url, name } = file_link;
        let metadata = self.fetch_metadata(&url).await?;

        let filename = match name {
            FileName::Known(filename) => filename,
            FileName::Placeholder(placeholder) => {
                self.resolve_filename(&url, placeholder, &metadata)
            }
        };
        let final_file_path = self.output_dir.join(&filename);

        // Claimed before looking at the disk, so that a download completing
        // in the meantime is seen as completed below.
        if let Err(holder) = session.claim_name(&filename, &url) {
            return if holder == url {
                Ok(DownloadOutcome::Skipped(format!(
                    "Skipping {filename} because the same link is already being downloaded"
                )))
            } else {
                Err(DlmError::FileNameInUse {
                    name: filename,
                    url: holder,
                })
            };
        }

        // skip completed download (needed for the case where filename was resolved via headers)
        if final_file_path.exists() {
            return already_completed_message(&final_file_path, &filename).await;
        }

        // setup progress bar for the file
        pb_dl.set_message(self.pb_manager.message_progress_bar(&filename));
        // Unset an unknown length explicitly: the bar may carry the total of
        // an earlier attempt, and indicatif's `reset` leaves the length alone.
        match metadata.content_length {
            Some(total_size) => pb_dl.set_length(total_size),
            None => pb_dl.unset_length(),
        }

        let tmp_name = self.output_dir.join(format!("{filename}{PART_SUFFIX}"));
        let resume_action = compute_resume_action(
            pb_dl,
            self.pb_manager,
            metadata.content_length,
            metadata.supports_range,
            &tmp_name,
        )
        .await?;

        let range = match resume_action {
            ResumeAction::Fresh => None,
            ResumeAction::Resume(range) => Some(range),
            // Fast-path: the .part already holds the complete body (e.g. a
            // prior run was killed between the last chunk and the rename).
            // Finalize it without issuing a GET.
            ResumeAction::AlreadyComplete => {
                let size = tfs::metadata(&tmp_name).await?.len();
                return finalize_download(&tmp_name, &final_file_path, &filename, size).await;
            }
        };

        let (response, file) = self
            .start_transfer(&url, range, &tmp_name, &filename, pb_dl)
            .await?;
        let final_file_size = self.stream_to_file(response, file, session, pb_dl).await?;
        self.check_complete(metadata.content_length, final_file_size, &filename)?;
        finalize_download(&tmp_name, &final_file_path, &filename, final_file_size).await
    }

    /// Send the download request, for the rest of the body when `range` is
    /// given, and open the `.part` file its response is to be written to.
    async fn start_transfer(
        &self,
        url: &str,
        range: Option<HeaderValue>,
        tmp_name: &Path,
        filename: &str,
        pb_dl: &ProgressBar,
    ) -> Result<(Response, tfs::File), DlmError> {
        let resuming = range.is_some();
        let response = ensure_success(self.client.get(url, range).send().await?)?;
        let status = response.status();

        // no need for a BufWriter because the HTTP chunks are rather large
        if resuming && status == StatusCode::PARTIAL_CONTENT {
            let file = tfs::OpenOptions::new().append(true).open(tmp_name).await?;
            return Ok((response, file));
        }

        // A resume only holds if the server actually answers with a partial
        // body. Some servers advertise `Accept-Ranges` on HEAD yet ignore the
        // `Range` header on GET and reply `200` with the whole resource:
        // appending that to the `.part` would corrupt it, so the download
        // restarts from scratch instead.
        if resuming {
            self.pb_manager.warn_above_progress_bars(&format!(
                "Server ignored the range request for {filename} and answered {status}, restarting the download from scratch"
            ));
            prime_position(pb_dl, 0);
        }
        // truncates any stale .part
        let file = tfs::File::create(tmp_name).await?;
        Ok((response, file))
    }

    /// Write the body to `file` chunk by chunk, and return the size the file
    /// ends up with - what a resumed `.part` already held included.
    async fn stream_to_file(
        &self,
        mut response: Response,
        mut file: tfs::File,
        session: &LinkSession<'_>,
        pb_dl: &ProgressBar,
    ) -> Result<u64, DlmError> {
        // Two distinct timeouts guard the body stream:
        // - `first_byte_timeout` bounds the wait for the server to *start*
        //   sending the body. Slow-to-respond servers (high time-to-first-byte,
        //   redirect/queueing latency) can legitimately need much longer than a
        //   stall, so this uses the generous read timeout; `0` waits forever.
        // - `stall_timeout` bounds the gap between subsequent chunks once the
        //   body is flowing, catching a connection that goes silent mid-transfer.
        // A read timeout of `0` asks to wait however long it takes, so it
        // turns both off.
        let timeout_after =
            |secs: u32| (self.read_timeout_secs > 0).then(|| Duration::from_secs(u64::from(secs)));
        let first_byte_timeout = timeout_after(self.read_timeout_secs);
        let stall_timeout = timeout_after(self.connection_timeout_secs);

        let mut size_on_disk = file.metadata().await?.len();
        let mut next_timeout = first_byte_timeout;
        let mut first_chunk = true;
        loop {
            let next_chunk = response.chunk();
            let chunk = match next_timeout {
                Some(t) => timeout(t, next_chunk).await??,
                None => next_chunk.await?,
            };
            let Some(chunk) = chunk else { break };
            if first_chunk {
                // Start the speed/ETA clock from the first received byte, leaving
                // out connection setup and the (possibly long) wait for a slow
                // server to begin responding, which would otherwise skew the
                // displayed speed and ETA. `reset_elapsed` also resets the ETA
                // estimator (Reset::Elapsed).
                pb_dl.reset_elapsed();
                first_chunk = false;
                next_timeout = stall_timeout;
            }
            file.write_all(&chunk).await?;
            let chunk_len = chunk.len() as u64;
            pb_dl.inc(chunk_len);
            size_on_disk += chunk_len;
            session.record_size(size_on_disk);
            // counted as it arrives rather than from the final file size, so a
            // download that fails later still reports the traffic it caused
            self.stats.add_downloaded_bytes(chunk_len);
        }
        file.flush().await?; // flush buffer → OS
        file.sync_all().await?; // sync OS → disk
        Ok(file.metadata().await?.len())
    }

    /// Check the size on disk against the one the server announced, if any.
    fn check_complete(
        &self,
        expected: Option<u64>,
        actual: u64,
        filename: &str,
    ) -> Result<(), DlmError> {
        match expected {
            Some(expected) if actual != expected => {
                Err(DlmError::IncompleteDownload { expected, actual })
            }
            Some(_) => Ok(()),
            None => {
                self.pb_manager.warn_above_progress_bars(&format!(
                    "No Content-Length available for {filename}, cannot verify download completeness"
                ));
                Ok(())
            }
        }
    }

    /// Name a file whose URL does not: after `Content-Disposition`, then after
    /// the URL the request was redirected to, then after the placeholder.
    fn resolve_filename(
        &self,
        url: &str,
        placeholder: String,
        metadata: &ResourceMetadata,
    ) -> String {
        // The Content-Disposition name is the server's own word on what the
        // file is called, so it is used as is - extension or not (`README`).
        if let Some(filename) = &metadata.disposition_filename {
            return filename.clone();
        }

        // Without a redirect this derives the placeholder again. A target
        // that names nothing (`https://example.com/`) is no reason to fail.
        // One that only has a query to tell it apart (`/blob?signature=…`) is
        // passed over: signed URLs differ on every request, so naming the file
        // after them would leave a new `.part` behind each attempt and never
        // resume any.
        let has_query = metadata.final_url.query().is_some_and(|q| !q.is_empty());
        match FileName::from_url(&metadata.final_url) {
            Some(FileName::Known(filename)) => filename,
            Some(FileName::Placeholder(filename)) if !has_query && filename != placeholder => {
                filename
            }
            _ => {
                self.pb_manager
                    .warn_above_progress_bars(&format!("No extension found for {url}"));
                placeholder
            }
        }
    }
}

/// Turn a non-success response into the error reporting its status.
fn ensure_success(response: Response) -> Result<Response, DlmError> {
    let status = response.status();
    if status.is_success() {
        Ok(response)
    } else {
        Err(DlmError::ResponseStatusNotSuccess {
            status_code: status.as_u16(),
        })
    }
}

/// What to do with a `.part` file when (re)starting a download.
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
enum ResumeAction {
    /// Download the whole body fresh, truncating any existing `.part`.
    Fresh,
    /// Resume an existing `.part` by requesting an open-ended range from the
    /// given offset (e.g. `bytes=1024-`). The server has the last word: one
    /// that ignores the range and answers `200` with the whole body makes the
    /// download restart from scratch.
    Resume(HeaderValue),
    /// The `.part` already holds the complete body — finalize without a GET.
    AlreadyComplete,
}

/// `bytes=<offset>-`, everything from `offset` on.
fn resume_range(offset: u64) -> HeaderValue {
    HeaderValue::from_str(&format!("bytes={offset}-")).expect("digits are valid in a header")
}

/// Move the bar to `pos` without letting the jump look like a transfer.
///
/// `set_position` feeds the rate estimator, so priming a resumed download with
/// its offset reads as that many bytes arriving instantly - an enormous speed
/// and an ETA of zero, displayed for as long as the GET takes to start
/// answering. Dropping the sample right away leaves the bar with no estimate,
/// which renders as `--` until the first real byte.
fn prime_position(pb_dl: &ProgressBar, pos: u64) {
    pb_dl.set_position(pos);
    pb_dl.reset_eta();
    // `set_position` has already drawn a frame carrying the bogus estimate,
    // and without a steady tick the next draw only comes with the first byte -
    // which is precisely the long wait this is about. Redraw now so the
    // corrected `--` is what stays on screen.
    pb_dl.tick();
}

/// Decide how to (re)start a download given the state of any `.part` file on
/// disk and what the server advertises. Also primes the progress bar position.
async fn compute_resume_action(
    pb_dl: &ProgressBar,
    pb_manager: &ProgressBarManager,
    content_length: Option<u64>,
    supports_range: bool,
    tmp_name: &Path,
) -> Result<ResumeAction, DlmError> {
    if !tmp_name.exists() {
        if !supports_range {
            let log = format!(
                "The download of file {} should not be interrupted because the server does not support resuming the download (range bytes)",
                tmp_name.display()
            );
            pb_manager.warn_above_progress_bars(&log);
        }
        return Ok(ResumeAction::Fresh);
    }

    // get existing file size
    let tmp_size = tfs::metadata(tmp_name).await?.len();
    // why the .part cannot be used, for the cases that start over
    let restart_reason = match (supports_range, content_length) {
        (true, Some(cl)) => match tmp_size.cmp(&cl) {
            // already fully downloaded — finalize without re-fetching
            Ordering::Equal => {
                prime_position(pb_dl, tmp_size);
                return Ok(ResumeAction::AlreadyComplete);
            }
            // genuine partial — resume from the current offset. An open-ended
            // `bytes=N-` range lets the server stream to EOF and dodges the
            // off-by-one of naming an explicit (inclusive) last byte index.
            Ordering::Less => {
                // set the progress bar to the current size; the elapsed/ETA
                // clock is (re)started from the first byte in `download`.
                prime_position(pb_dl, tmp_size);
                return Ok(ResumeAction::Resume(resume_range(tmp_size)));
            }
            // stale/corrupt .part bigger than the resource
            Ordering::Greater => format!("it is larger than the expected {cl} bytes"),
        },
        // unknown total — can't tell where the body ends, so the .part can't
        // be safely resumed
        (true, None) => "the server did not report a content length".to_string(),
        // server can't serve a partial body
        (false, _) => "the server does not support resuming the download (range bytes)".to_string(),
    };

    pb_manager.warn_above_progress_bars(&format!(
        "Found part file {} with size {tmp_size} but it will be overridden because {restart_reason}",
        tmp_name.display()
    ));
    prime_position(pb_dl, 0);
    Ok(ResumeAction::Fresh)
}

/// Build the "already completed, skipping" message for a destination file
/// that exists before the download starts.
async fn already_completed_message(
    final_file_path: &Path,
    filename: &str,
) -> Result<DownloadOutcome, DlmError> {
    let final_file_size = tfs::metadata(final_file_path).await?.len();
    Ok(DownloadOutcome::Skipped(format!(
        "Skipping {filename} because the file is already completed [{}]",
        HumanBytes(final_file_size)
    )))
}

/// Move a completed `.part` to its final path, guarding against a file that
/// appeared at the destination in the meantime.
async fn finalize_download(
    tmp_name: &Path,
    final_file_path: &Path,
    filename: &str,
    final_file_size: u64,
) -> Result<DownloadOutcome, DlmError> {
    // check if the destination already has a finished file
    if tfs::metadata(final_file_path).await.is_ok() {
        return Err(DlmError::DestinationExists {
            path: final_file_path.to_path_buf(),
        });
    }

    // rename part file to final
    tfs::rename(tmp_name, final_file_path).await?;
    Ok(DownloadOutcome::Completed(format!(
        "Completed {} [{}]",
        filename,
        HumanBytes(final_file_size)
    )))
}

#[cfg(test)]
mod compute_resume_action_tests {
    use super::*;
    use indicatif::ProgressBar;
    use std::path::PathBuf;
    use tempfile::tempdir;

    /// Create a `.part` file of exactly `size` bytes inside `dir`.
    fn make_part(dir: &Path, size: u64) -> PathBuf {
        let path = dir.join("file.part");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(size).unwrap();
        path
    }

    #[tokio::test]
    async fn no_part_file_starts_fresh() {
        let dir = tempdir().unwrap();
        let tmp_name = dir.path().join("missing.part");
        let pb = ProgressBar::hidden();
        let pbm = ProgressBarManager::hidden();

        let action = compute_resume_action(&pb, &pbm, Some(100), true, &tmp_name)
            .await
            .unwrap();

        assert_eq!(action, ResumeAction::Fresh);
    }

    #[tokio::test]
    async fn no_part_file_starts_fresh_even_without_range_support() {
        let dir = tempdir().unwrap();
        let tmp_name = dir.path().join("missing.part");
        let pb = ProgressBar::hidden();
        let pbm = ProgressBarManager::hidden();

        let action = compute_resume_action(&pb, &pbm, Some(100), false, &tmp_name)
            .await
            .unwrap();

        assert_eq!(action, ResumeAction::Fresh);
    }

    #[tokio::test]
    async fn part_equal_to_content_length_is_already_complete() {
        let dir = tempdir().unwrap();
        let tmp_name = make_part(dir.path(), 100);
        let pb = ProgressBar::hidden();
        let pbm = ProgressBarManager::hidden();

        let action = compute_resume_action(&pb, &pbm, Some(100), true, &tmp_name)
            .await
            .unwrap();

        assert_eq!(action, ResumeAction::AlreadyComplete);
        assert_eq!(pb.position(), 100);
    }

    /// Priming the bar with the resumed offset must not look like a transfer.
    /// The jump from 0 to the offset happens instantly, and feeding it to the
    /// rate estimator makes the bar advertise an enormous speed and an ETA of
    /// zero for the whole time the GET is still connecting (issue #444).
    #[tokio::test]
    async fn resumed_bar_advertises_no_speed_before_the_first_byte() {
        let dir = tempdir().unwrap();
        let tmp_name = make_part(dir.path(), 40 * 1024 * 1024);
        let pb = ProgressBar::hidden();
        pb.set_length(100 * 1024 * 1024);
        let pbm = ProgressBarManager::hidden();

        let action = compute_resume_action(&pb, &pbm, Some(100 * 1024 * 1024), true, &tmp_name)
            .await
            .unwrap();

        assert!(matches!(action, ResumeAction::Resume(_)));
        assert_eq!(pb.position(), 40 * 1024 * 1024);
        assert_eq!(
            pb.per_sec(),
            0.0,
            "the resumed offset must not be counted as bytes transferred now"
        );
    }

    #[tokio::test]
    async fn part_larger_than_content_length_restarts_fresh() {
        let dir = tempdir().unwrap();
        let tmp_name = make_part(dir.path(), 150);
        let pb = ProgressBar::hidden();
        pb.set_position(150);
        let pbm = ProgressBarManager::hidden();

        let action = compute_resume_action(&pb, &pbm, Some(100), true, &tmp_name)
            .await
            .unwrap();

        assert_eq!(action, ResumeAction::Fresh);
        assert_eq!(pb.position(), 0);
    }

    #[tokio::test]
    async fn part_smaller_than_content_length_resumes_from_offset() {
        let dir = tempdir().unwrap();
        let tmp_name = make_part(dir.path(), 40);
        let pb = ProgressBar::hidden();
        let pbm = ProgressBarManager::hidden();

        let action = compute_resume_action(&pb, &pbm, Some(100), true, &tmp_name)
            .await
            .unwrap();

        assert_eq!(
            action,
            ResumeAction::Resume(HeaderValue::from_static("bytes=40-"))
        );
        assert_eq!(pb.position(), 40);
    }

    #[tokio::test]
    async fn part_without_range_support_is_overridden() {
        let dir = tempdir().unwrap();
        let tmp_name = make_part(dir.path(), 40);
        let pb = ProgressBar::hidden();
        pb.set_position(40);
        let pbm = ProgressBarManager::hidden();

        let action = compute_resume_action(&pb, &pbm, Some(100), false, &tmp_name)
            .await
            .unwrap();

        assert_eq!(action, ResumeAction::Fresh);
        assert_eq!(pb.position(), 0);
    }

    #[tokio::test]
    async fn part_without_content_length_is_overridden() {
        let dir = tempdir().unwrap();
        let tmp_name = make_part(dir.path(), 40);
        let pb = ProgressBar::hidden();
        pb.set_position(40);
        let pbm = ProgressBarManager::hidden();

        let action = compute_resume_action(&pb, &pbm, None, true, &tmp_name)
            .await
            .unwrap();

        assert_eq!(action, ResumeAction::Fresh);
        assert_eq!(pb.position(), 0);
    }
}

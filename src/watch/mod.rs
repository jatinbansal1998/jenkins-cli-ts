//! Following a build to its end, shared by `build`, `wait`, `logs` and
//! `cancel`: polling helpers here (ported from `src/commands/watch-utils.ts`),
//! the live status line in `output` and the desktop notification in `notify`.

pub mod notify;
pub mod output;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use crate::config::resolve::assert_protected_mutation_allowed;
use crate::context::Context;
use crate::error::{CliError, ErrorCode};
use crate::format::format_duration;
use crate::jenkins::client::JenkinsClient;
use crate::jenkins::http::is_jenkins_unavailable;
use crate::jenkins::models::{LastBuildSummary, QueueItemSummary};
use crate::jenkins::urls::{are_same_job_urls, normalize_optional_job_url};
use crate::prompts::RawMode;
use crate::session::Session;
use crate::util::parse_duration_ms;

/// How long a watch keeps polling while Jenkins cannot answer.
pub const JENKINS_UNAVAILABLE_LIMIT_MS: u64 = 10 * 60_000;
/// While Jenkins is unavailable, polls back off up to this delay.
const UNAVAILABLE_MAX_DELAY_MS: u64 = 30_000;
const DEFAULT_WATCH_INTERVAL_MS: u64 = 5_000;
const WATCH_INTERVAL_RAMP_STEP_MS: u64 = 1_000;

/// Delay before the next watch poll. An explicit interval is used as is.
/// Otherwise polls start at 1s and grow by 1s up to the default, so a short
/// build reports as soon as it finishes while a long one costs no extra load.
pub fn next_watch_poll_ms(completed_polls: u64, interval_ms: Option<u64>) -> u64 {
    interval_ms.unwrap_or_else(|| {
        DEFAULT_WATCH_INTERVAL_MS.min((completed_polls + 1) * WATCH_INTERVAL_RAMP_STEP_MS)
    })
}

/// `--interval`; `None` when absent or blank, so polls ramp up.
pub fn parse_watch_interval_ms(value: Option<&str>) -> Result<Option<u64>, CliError> {
    let Some(value) = value.filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    let interval = parse_duration_ms(value, "--interval")?;
    if interval == 0 {
        return Err(CliError::usage(
            "Invalid --interval value.",
            vec!["Use an interval greater than 0ms (e.g. --interval 5s).".to_string()],
        ));
    }
    Ok(Some(interval))
}

/// Keeps a watch polling while Jenkins is temporarily unavailable, as while
/// the controller restarts. Watches only read an existing build or queue
/// item, so repeating a poll is safe. Each caller shows the messages its own
/// way: a live spinner keeps them in scrollback.
pub struct JenkinsOutage {
    poll_interval_ms: u64,
    started_at: Option<Instant>,
    delay_ms: u64,
}

impl JenkinsOutage {
    /// `interval_ms` is the watch's explicit interval; `None` backs off from
    /// the default.
    pub fn new(interval_ms: Option<u64>) -> JenkinsOutage {
        let poll_interval_ms = interval_ms.unwrap_or(DEFAULT_WATCH_INTERVAL_MS);
        JenkinsOutage {
            poll_interval_ms,
            started_at: None,
            delay_ms: poll_interval_ms,
        }
    }

    /// How long to wait before the next poll, or `error` back when it does
    /// not mean Jenkins is unavailable or the outage outlasted the limit.
    pub fn retry_delay_ms(
        &mut self,
        error: CliError,
        report: &mut dyn FnMut(&str),
    ) -> Result<u64, CliError> {
        if !is_jenkins_unavailable(&error) {
            return Err(error);
        }
        let Some(started_at) = self.started_at else {
            self.started_at = Some(Instant::now());
            self.delay_ms = self.poll_interval_ms;
            report(&format!(
                "Jenkins is unavailable, retrying for up to {}. {}",
                format_duration(JENKINS_UNAVAILABLE_LIMIT_MS as i64),
                error.message
            ));
            return Ok(self.delay_ms);
        };
        let elapsed_ms = started_at.elapsed().as_millis() as u64;
        if elapsed_ms >= JENKINS_UNAVAILABLE_LIMIT_MS {
            return Err(CliError::new(
                ErrorCode::JenkinsUnreachable,
                format!(
                    "Jenkins stayed unavailable for {}, so the watch stopped. {}",
                    format_duration(elapsed_ms as i64),
                    error.message
                ),
                vec![
                    "The build may still be running. Check it with `status`, or resume with `wait`."
                        .to_string(),
                ],
            )
            .caused_by(error));
        }
        self.delay_ms =
            (self.delay_ms * 2).min(self.poll_interval_ms.max(UNAVAILABLE_MAX_DELAY_MS));
        Ok(self.delay_ms)
    }

    /// Call after a poll succeeds.
    pub fn recovered(&mut self, report: &mut dyn FnMut(&str)) {
        if let Some(started_at) = self.started_at.take() {
            report(&format!(
                "Jenkins is reachable again after {}.",
                format_duration(started_at.elapsed().as_millis() as i64)
            ));
        }
    }
}

/// The job's newest build, if it is the one a watch is waiting for: a build
/// newer than the one seen before the trigger. The baseline itself is never
/// the watched build, even while it is still running: a build queued behind
/// it has not started yet.
pub async fn find_watched_build(
    client: &JenkinsClient,
    job_url: &str,
    baseline_build_number: Option<i64>,
) -> Result<Option<LastBuildSummary>, CliError> {
    let Some(last) = client.get_last_build(job_url).await? else {
        return Ok(None);
    };
    let watched = baseline_build_number.is_none_or(|baseline| last.build_number > baseline);
    Ok(watched.then_some(last))
}

/// The build a trigger started, found as the job's newest build above the
/// trigger's baseline. Only a build can be told apart this way: the job's
/// running build or newest queue item may be someone else's, so until it
/// starts there is nothing to act on.
pub async fn started_triggered_build(
    client: &JenkinsClient,
    job_url: &str,
    baseline: i64,
) -> Result<LastBuildSummary, CliError> {
    find_watched_build(client, job_url, Some(baseline))
        .await?
        .ok_or_else(|| {
            CliError::new(
                ErrorCode::NoActiveBuild,
                "The triggered build has not started yet; nothing was done.",
                vec!["Try again once it has started.".to_string()],
            )
        })
}

/// The job's most recently queued item.
pub fn find_queue_item_for_job<'a>(
    items: &'a [QueueItemSummary],
    job_url: &str,
) -> Option<&'a QueueItemSummary> {
    // The first of equal timestamps wins, as the TS stable sort kept it.
    items
        .iter()
        .filter(|item| are_same_job_urls(item.job_url.as_deref(), Some(job_url)))
        .fold(
            None,
            |newest: Option<&QueueItemSummary>, item| match newest {
                Some(newest)
                    if newest.in_queue_since.unwrap_or(0) >= item.in_queue_since.unwrap_or(0) =>
                {
                    Some(newest)
                }
                _ => Some(item),
            },
        )
}

/// What a key pressed during a watch asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchAction {
    /// Esc: stop watching; the build keeps running.
    Stop,
    /// `c`: cancel the watched build.
    Cancel,
}

/// The first key that asked for something, until cleared.
struct ControlState {
    action: Mutex<Option<WatchAction>>,
    notify: Notify,
    done: AtomicBool,
}

/// The watch keys on a terminal: Esc stops watching, `c` cancels the build.
/// A thread reads stdin in raw mode and checks between keys whether the
/// watch ended, so a key typed after it reaches the next prompt. As in TS,
/// raw mode turns Ctrl-C into a plain key, which the watch ignores.
pub struct WatchControls {
    state: Arc<ControlState>,
    reader: Option<std::thread::JoinHandle<()>>,
    _raw: RawMode,
}

impl WatchControls {
    /// `None` unless stdin and stdout are both terminals, as in TS.
    pub fn listen(ctx: &Context) -> Option<WatchControls> {
        if !ctx.stdin_is_tty || !ctx.stdout_is_tty {
            return None;
        }
        listen_on_stdin()
    }

    pub fn action(&self) -> Option<WatchAction> {
        *self.state.action.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// After a cancel request, so the next key counts again.
    pub fn clear(&self) {
        *self.state.action.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl Drop for WatchControls {
    fn drop(&mut self) {
        self.state.done.store(true, Ordering::SeqCst);
        if let Some(reader) = self.reader.take() {
            // The reader checks `done` at least every READ_POLL_MS.
            let _ = reader.join();
        }
    }
}

/// How often the reader thread checks whether the watch ended.
const READ_POLL_MS: u16 = 50;

fn listen_on_stdin() -> Option<WatchControls> {
    let raw = RawMode::enter();
    let state = Arc::new(ControlState {
        action: Mutex::new(None),
        notify: Notify::new(),
        done: AtomicBool::new(false),
    });
    let reader = std::thread::spawn({
        let state = state.clone();
        move || read_watch_keys(&state)
    });
    Some(WatchControls {
        state,
        reader: Some(reader),
        _raw: raw,
    })
}

/// Records the first key chunk that asks for something.
fn record_keys(state: &ControlState, chunk: &[u8]) {
    if let Some(action) = watch_key_action(chunk) {
        let mut current = state.action.lock().unwrap_or_else(|e| e.into_inner());
        if current.is_none() {
            *current = Some(action);
            state.notify.notify_one();
        }
    }
}

#[cfg(unix)]
fn read_watch_keys(state: &ControlState) {
    let mut buffer = [0u8; 64];
    while !state.done.load(Ordering::SeqCst) {
        let mut poll = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for the length given.
        let ready = unsafe { libc::poll(&mut poll, 1, i32::from(READ_POLL_MS)) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if ready == 0 {
            continue;
        }
        // A key that arrives after the watch ended belongs to the next
        // prompt, as in TS, which stopped listening the moment it ended.
        if state.done.load(Ordering::SeqCst) {
            return;
        }
        // SAFETY: reads at most the buffer's length into it.
        let read =
            unsafe { libc::read(libc::STDIN_FILENO, buffer.as_mut_ptr().cast(), buffer.len()) };
        if read <= 0 {
            if read < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
                continue;
            }
            return;
        }
        record_keys(state, &buffer[..read as usize]);
    }
}

/// Waits on the console handle with a timeout, so the thread sees the watch
/// end between keys, and reads key events as Node's raw mode turned them
/// into bytes.
#[cfg(windows)]
fn read_watch_keys(state: &ControlState) {
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, INPUT_RECORD, KEY_EVENT, ReadConsoleInputW, STD_INPUT_HANDLE,
    };
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    // SAFETY: GetStdHandle has no preconditions.
    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    let mut records = [INPUT_RECORD::default(); 16];
    while !state.done.load(Ordering::SeqCst) {
        // SAFETY: waits on the process's own stdin handle.
        let waited = unsafe { WaitForSingleObject(handle, u32::from(READ_POLL_MS)) };
        if waited == WAIT_TIMEOUT {
            continue;
        }
        // A key after the watch ended is the next prompt's, as on unix.
        if waited != WAIT_OBJECT_0 || state.done.load(Ordering::SeqCst) {
            return;
        }
        let mut read = 0u32;
        // SAFETY: reads at most the buffer's length of records into it.
        let ok = unsafe {
            ReadConsoleInputW(
                handle,
                records.as_mut_ptr(),
                records.len() as u32,
                &mut read,
            )
        };
        if ok == 0 {
            return;
        }
        let mut chunk = Vec::new();
        for record in &records[..read as usize] {
            if u32::from(record.EventType) != KEY_EVENT {
                continue;
            }
            // SAFETY: the record is a key event, checked above.
            let key = unsafe { record.Event.KeyEvent };
            if key.bKeyDown == 0 {
                continue;
            }
            // SAFETY: both union fields are a u16.
            let unit = unsafe { key.uChar.UnicodeChar };
            chunk.extend(key_event_bytes(
                key.wVirtualKeyCode,
                unit,
                key.dwControlKeyState,
            ));
        }
        record_keys(state, &chunk);
    }
}

/// The bytes libuv's raw console mode emitted for one key press: the
/// character in UTF-8, after an Esc when Alt is held; for a navigation or
/// function key, a VT sequence, of which only its leading Esc matters here.
/// Ctrl-C is the byte 3, a plain key.
#[cfg(windows)]
fn key_event_bytes(virtual_key: u16, unit: u16, control_state: u32) -> Vec<u8> {
    use windows_sys::Win32::System::Console::{LEFT_ALT_PRESSED, RIGHT_ALT_PRESSED};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        VK_CLEAR, VK_DELETE, VK_DOWN, VK_END, VK_F1, VK_F12, VK_HOME, VK_INSERT, VK_LEFT, VK_NEXT,
        VK_PRIOR, VK_RIGHT, VK_UP,
    };

    if unit == 0 {
        let vt_key = matches!(
            virtual_key,
            VK_CLEAR
                | VK_DELETE
                | VK_DOWN
                | VK_END
                | VK_HOME
                | VK_INSERT
                | VK_LEFT
                | VK_NEXT
                | VK_PRIOR
                | VK_RIGHT
                | VK_UP
        ) || (VK_F1..=VK_F12).contains(&virtual_key);
        return if vt_key { vec![0x1b] } else { Vec::new() };
    }
    let mut bytes = Vec::new();
    if control_state & (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED) != 0 {
        bytes.push(0x1b);
    }
    // A lone surrogate half is neither Esc nor `c`, so it is dropped.
    if let Some(character) = char::from_u32(u32::from(unit)) {
        let mut buffer = [0u8; 4];
        bytes.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
    }
    bytes
}

/// A chunk of key bytes as TS read it: any Esc byte (arrow keys included)
/// stops, else any `c` cancels.
fn watch_key_action(chunk: &[u8]) -> Option<WatchAction> {
    if chunk.contains(&0x1b) {
        Some(WatchAction::Stop)
    } else if chunk.iter().any(|byte| byte.eq_ignore_ascii_case(&b'c')) {
        Some(WatchAction::Cancel)
    } else {
        None
    }
}

/// Sleeps between polls; a watch key ends the wait early.
pub async fn wait_for_poll_interval(controls: Option<&WatchControls>, ms: u64) {
    let sleep = tokio::time::sleep(Duration::from_millis(ms));
    let Some(controls) = controls else {
        sleep.await;
        return;
    };
    if controls.action().is_some() {
        return;
    }
    tokio::select! {
        () = sleep => {}
        () = controls.state.notify.notified() => {}
    }
}

/// What the cancel key did.
pub enum WatchCancel {
    /// A stop was requested; the watch follows the build to its end.
    Build {
        build_url: String,
        build_number: Option<i64>,
        message: String,
    },
    /// The queue item is gone; the watch ends.
    Queue { message: String },
}

/// Cancels whatever the watch follows: its build, else its queue item, else
/// the job's running build or newest queue item.
pub async fn request_cancellation_for_watch_target(
    session: &Session,
    job_url: Option<&str>,
    build_url: Option<&str>,
    queue_url: Option<&str>,
) -> Result<WatchCancel, CliError> {
    // Watching itself reads only, but the cancel key writes to Jenkins.
    assert_protected_mutation_allowed(&session.env)?;
    let client = &session.client;
    let requested = |build_url: String, build_number: Option<i64>| WatchCancel::Build {
        message: format!("Cancellation requested for build: {build_url}"),
        build_url,
        build_number,
    };
    if let Some(build_url) = build_url.map(str::trim).filter(|url| !url.is_empty()) {
        client.stop_build(build_url).await?;
        return Ok(requested(build_url.to_string(), None));
    }
    if let Some(queue_url) = queue_url.map(str::trim).filter(|url| !url.is_empty()) {
        if client.cancel_queue_item(queue_url).await? {
            return Ok(WatchCancel::Queue {
                message: format!("Cancelled queue item: {queue_url}"),
            });
        }
        // The job's running build may be someone else's, so it is no
        // stand-in for the watched queue item.
        return Err(CliError::new(
            ErrorCode::NoActiveBuild,
            format!("Queue item {queue_url} is no longer in the queue; nothing was cancelled."),
            vec!["The watch continues. Press c again once the build has started.".to_string()],
        ));
    }
    if let Some(job_url) = normalize_optional_job_url(job_url) {
        if let Some(last) = client.get_last_build(&job_url).await?
            && last.building
        {
            client.stop_build(&last.build_url).await?;
            return Ok(requested(last.build_url, Some(last.build_number)));
        }
        let items = client.list_queue_items().await?;
        if let Some(item) = find_queue_item_for_job(&items, &job_url)
            && client.cancel_queue_item(&item.queue_url).await?
        {
            return Ok(WatchCancel::Queue {
                message: format!("Cancelled queue item: {}", item.queue_url),
            });
        }
    }
    Err(CliError::new(
        ErrorCode::NoActiveBuild,
        "No running or queued build found for the current watch.",
        vec!["The build may have already completed.".to_string()],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_keys_decode_as_ts_read_them() {
        let cases: [(&[u8], Option<WatchAction>); 9] = [
            (b"\x1b", Some(WatchAction::Stop)),
            // An arrow key's sequence starts with Esc, so it stops too.
            (b"\x1b[A", Some(WatchAction::Stop)),
            (b"c", Some(WatchAction::Cancel)),
            (b"C", Some(WatchAction::Cancel)),
            (b"xyc", Some(WatchAction::Cancel)),
            // Esc wins over a `c` in the same chunk.
            (b"c\x1b", Some(WatchAction::Stop)),
            // Ctrl-C is a plain key in raw mode, and ignored.
            (b"\x03", None),
            (b"q", None),
            (b"", None),
        ];
        for (chunk, expected) in cases {
            assert_eq!(watch_key_action(chunk), expected, "{chunk:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn console_key_events_become_the_bytes_node_read() {
        use windows_sys::Win32::System::Console::LEFT_ALT_PRESSED;
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            VK_C, VK_CONTROL, VK_ESCAPE, VK_F5, VK_UP,
        };
        assert_eq!(key_event_bytes(VK_ESCAPE, 0x1b, 0), b"\x1b");
        assert_eq!(key_event_bytes(VK_C, u16::from(b'c'), 0), b"c");
        assert_eq!(key_event_bytes(VK_C, 3, 0), b"\x03");
        assert_eq!(key_event_bytes(VK_UP, 0, 0), b"\x1b");
        assert_eq!(key_event_bytes(VK_F5, 0, 0), b"\x1b");
        assert_eq!(
            key_event_bytes(VK_C, u16::from(b'c'), LEFT_ALT_PRESSED),
            b"\x1bc"
        );
        assert!(key_event_bytes(VK_CONTROL, 0, 0).is_empty());
        assert_eq!(key_event_bytes(0, 0xe9, 0), "é".as_bytes());
    }
}

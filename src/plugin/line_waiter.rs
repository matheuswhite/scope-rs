//! Matching of received lines for `serial.send_and_wait` / `rtt.send_and_wait`.

use regex::bytes::Regex;
use std::{
    collections::VecDeque,
    sync::LazyLock,
    time::{Duration, Instant},
};

/// An ANSI control sequence (CSI), as a shell uses to color its output.
static ANSI_ESCAPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").unwrap());

/// After a call ends without its reply (timeout or cancel), how long the device
/// must stay quiet before the next call is sent: a late reply that arrives in
/// the meantime is dropped instead of answering that call.
const QUIET_AFTER_FAILURE: Duration = Duration::from_millis(300);

/// The longest a late reply holds the next call back.
const MAX_DRAIN: Duration = Duration::from_secs(5);

/// What a plugin waits for after sending, as `send_and_wait` built it from the
/// call arguments and the plugin's `M.config`.
#[derive(Clone, Debug)]
pub struct WaitSpec {
    pub expected: String,
    pub error_pattern: Option<String>,
    pub ignore: Vec<String>,
    /// Patterns removed from every received line before it is matched.
    pub strip: Vec<String>,
    /// The device's echo of what was sent: a line equal to one of these, or
    /// ending with a space and one of these.
    pub echoes: Vec<Vec<u8>>,
    /// Drop the echo line.
    pub ignore_echo: bool,
    /// Drop every line received before the echo, such as a late reply to an
    /// earlier command.
    pub sync_on_echo: bool,
    pub timeout: Option<Duration>,
}

/// The lines received before the expected one and the expected line itself,
/// or why the wait failed.
pub type WaitResult = Result<(Vec<Vec<u8>>, Vec<u8>), WaitError>;

#[derive(Clone, Debug, PartialEq)]
pub enum WaitError {
    /// The expected line did not arrive in time.
    Timeout,
    /// A line matched the error pattern.
    ErrorLine(Vec<u8>),
    /// The interface is not connected, or the link dropped during the call.
    Disconnected,
    /// The call was not made: an invalid pattern, or the wrong interface.
    Rejected(String),
}

impl WaitError {
    /// Whether the device caused the failure, so that sending again may help.
    pub fn retryable(&self) -> bool {
        !matches!(self, WaitError::Rejected(_))
    }

    pub fn message(&self) -> String {
        match self {
            WaitError::Timeout => "timeout".to_string(),
            WaitError::Disconnected => "disconnected".to_string(),
            WaitError::ErrorLine(line) => String::from_utf8_lossy(line).into_owned(),
            WaitError::Rejected(reason) => reason.clone(),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum WaitOutcome {
    /// The expected line arrived; `lines` are the ones received before it.
    Matched {
        lines: Vec<Vec<u8>>,
        matched: Vec<u8>,
    },
    /// A line matched the error pattern.
    Failed { line: Vec<u8> },
}

pub struct LineWaiter {
    expected: Regex,
    error: Option<Regex>,
    ignore: Vec<Regex>,
    strip: Vec<Regex>,
    echoes: Vec<Vec<u8>>,
    ignore_echo: bool,
    /// Whether the echo was seen, or is not waited for.
    synced: bool,
    /// Lines dropped because they came before the echo.
    before_echo: usize,
    timeout: Option<Duration>,
    deadline: Option<Instant>,
    lines: Vec<Vec<u8>>,
}

impl LineWaiter {
    pub fn new(spec: &WaitSpec) -> Result<Self, String> {
        let error = spec
            .error_pattern
            .as_deref()
            .map(|pattern| whole_line(pattern, "error_pattern"))
            .transpose()?;
        let ignore = spec
            .ignore
            .iter()
            .map(|pattern| whole_line(pattern, "ignore_msg"))
            .collect::<Result<_, _>>()?;
        let strip = spec
            .strip
            .iter()
            .map(|pattern| compile(pattern, &format!("(?-u){pattern}"), "strip_msg"))
            .collect::<Result<_, _>>()?;

        Ok(Self {
            expected: whole_line(&spec.expected, "expected")?,
            error,
            ignore,
            strip,
            synced: !spec.sync_on_echo || spec.echoes.iter().all(|echo| echo.is_empty()),
            before_echo: 0,
            echoes: spec.echoes.clone(),
            ignore_echo: spec.ignore_echo,
            timeout: spec.timeout,
            deadline: None,
            lines: vec![],
        })
    }

    /// Takes one received line, its terminator included.
    pub fn feed(&mut self, line: &[u8]) -> Option<WaitOutcome> {
        match self.step(line) {
            Step::Ended(outcome) => Some(outcome),
            Step::Skipped | Step::Kept => None,
        }
    }

    fn step(&mut self, line: &[u8]) -> Step {
        let mut line = ANSI_ESCAPE.replace_all(line, &b""[..]).into_owned();
        for strip in &self.strip {
            line = strip.replace_all(&line, &b""[..]).into_owned();
        }
        let line = trim_end(&line);

        if line.is_empty() {
            return Step::Skipped;
        }

        if self.is_echo(line) {
            self.synced = true;
            if self.ignore_echo {
                return Step::Skipped;
            }
        } else if !self.synced {
            self.before_echo += 1;
            return Step::Skipped;
        } else if self.ignore.iter().any(|re| re.is_match(line)) {
            return Step::Skipped;
        }

        if self.error.as_ref().is_some_and(|re| re.is_match(line)) {
            return Step::Ended(WaitOutcome::Failed {
                line: line.to_vec(),
            });
        }

        if self.expected.is_match(line) {
            return Step::Ended(WaitOutcome::Matched {
                lines: std::mem::take(&mut self.lines),
                matched: line.to_vec(),
            });
        }

        self.lines.push(line.to_vec());
        Step::Kept
    }

    fn is_echo(&self, line: &[u8]) -> bool {
        self.echoes
            .iter()
            .filter(|echo| !echo.is_empty())
            .any(|echo| {
                line == echo.as_slice()
                    || line
                        .strip_suffix(echo.as_slice())
                        .is_some_and(|before| before.ends_with(b" "))
            })
    }

    /// Starts the timeout, as the message is sent at `now`.
    pub fn start(&mut self, now: Instant) {
        self.deadline = self.timeout.and_then(|timeout| now.checked_add(timeout));
    }

    pub fn expired(&self, now: Instant) -> bool {
        self.deadline.is_some_and(|deadline| now >= deadline)
    }

    /// How many lines were dropped waiting for an echo that never came: a
    /// device that does not echo, with `sync_on_echo` on, times out on
    /// every call even though it answered.
    pub fn missed_echo(&self) -> usize {
        if self.synced { 0 } else { self.before_echo }
    }
}

enum Step {
    Skipped,
    Kept,
    Ended(WaitOutcome),
}

/// The `send_and_wait` calls in flight: a call is sent only once the one
/// before it has ended, and after a call that ended without its reply, only
/// once the device has been quiet for `QUIET_AFTER_FAILURE`.
pub struct WaitQueue<K> {
    waits: VecDeque<Queued<K>>,
    drain: Option<Drain>,
}

struct Queued<K> {
    key: K,
    message: Option<Vec<u8>>,
    waiter: LineWaiter,
}

/// The reply of a call that already ended, still being dropped.
struct Drain {
    waiter: LineWaiter,
    quiet_until: Instant,
    give_up_at: Instant,
}

impl Drain {
    fn new(waiter: LineWaiter, now: Instant) -> Self {
        Self {
            waiter,
            quiet_until: now + QUIET_AFTER_FAILURE,
            give_up_at: now + MAX_DRAIN,
        }
    }
}

impl<K> Default for WaitQueue<K> {
    fn default() -> Self {
        Self {
            waits: VecDeque::new(),
            drain: None,
        }
    }
}

impl<K> WaitQueue<K> {
    pub fn push(&mut self, key: K, message: Vec<u8>, waiter: LineWaiter) {
        self.waits.push_back(Queued {
            key,
            message: Some(message),
            waiter,
        });
    }

    /// The message of the call that has just become the one waiting, to be
    /// sent at `now`.
    pub fn next_to_send(&mut self, now: Instant) -> Option<Vec<u8>> {
        if let Some(drain) = &self.drain {
            if now < drain.quiet_until && now < drain.give_up_at {
                return None;
            }
            self.drain = None;
        }

        let active = self.waits.front_mut()?;
        let message = active.message.take()?;
        active.waiter.start(now);

        Some(message)
    }

    /// Takes one line received at `now` for the call whose message was sent,
    /// and returns that call's result when the line ends it.
    pub fn feed(&mut self, line: &[u8], now: Instant) -> Option<(K, WaitResult)> {
        if let Some(drain) = &mut self.drain {
            match drain.waiter.step(line) {
                Step::Ended(_) => self.drain = None,
                Step::Kept => drain.quiet_until = now + QUIET_AFTER_FAILURE,
                Step::Skipped => {}
            }
            return None;
        }

        let active = self.waits.front_mut()?;
        if active.message.is_some() {
            return None;
        }

        let result = match active.waiter.feed(line)? {
            WaitOutcome::Matched { lines, matched } => Ok((lines, matched)),
            WaitOutcome::Failed { line } => Err(WaitError::ErrorLine(line)),
        };
        let active = self
            .waits
            .pop_front()
            .expect("the active wait was just fed");

        Some((active.key, result))
    }

    /// Ends the call that was sent and has waited past its timeout.
    /// Ends the call that was sent without waiting for its reply, as the link
    /// it was sent on is gone.
    pub fn abort_active(&mut self) -> Option<K> {
        if self.waits.front()?.message.is_some() {
            return None;
        }
        self.waits.pop_front().map(|active| active.key)
    }

    /// Ends the call whose turn came while its message cannot be sent.
    pub fn refuse_next(&mut self) -> Option<K> {
        self.waits.pop_front().map(|next| next.key)
    }

    /// Ends the active call when its timeout has passed, returning it with
    /// the lines it dropped waiting for the echo ([`LineWaiter::missed_echo`]).
    pub fn expire(&mut self, now: Instant) -> Option<(K, usize)> {
        let active = self.waits.front()?;
        if active.message.is_some() || !active.waiter.expired(now) {
            return None;
        }

        let active = self.waits.pop_front()?;
        let missed_echo = active.waiter.missed_echo();
        self.drain = Some(Drain::new(active.waiter, now));

        Some((active.key, missed_echo))
    }

    pub fn contains(&self, key: &K) -> bool
    where
        K: PartialEq,
    {
        self.waits.iter().any(|queued| &queued.key == key)
    }

    /// Drops every call whose key matches, sent or not.
    pub fn cancel(&mut self, now: Instant, mut matches: impl FnMut(&K) -> bool) -> Vec<K> {
        let (cancelled, kept) = std::mem::take(&mut self.waits)
            .into_iter()
            .partition::<VecDeque<_>, _>(|queued| matches(&queued.key));
        self.waits = kept;

        let mut keys = vec![];
        for queued in cancelled {
            if queued.message.is_none() {
                self.drain = Some(Drain::new(queued.waiter, now));
            }
            keys.push(queued.key);
        }
        keys
    }
}

/// Compiles `pattern` to match a whole line, any byte included: Unicode mode
/// would keep `.` from matching a byte that is not valid UTF-8.
fn whole_line(pattern: &str, what: &str) -> Result<Regex, String> {
    compile(pattern, &format!("(?-u)^(?:{pattern})$"), what)
}

/// Compiles `wrapped`, the user's `pattern` with scope's additions; an error
/// is reported on `pattern` alone, in one line.
fn compile(pattern: &str, wrapped: &str, what: &str) -> Result<Regex, String> {
    Regex::new(wrapped).map_err(|err| {
        let err = Regex::new(pattern).err().unwrap_or(err).to_string();
        let reason = err
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default()
            .trim()
            .trim_start_matches("error: ")
            .to_string();
        format!("invalid {what} pattern \"{pattern}\": {reason}")
    })
}

fn trim_end(mut line: &[u8]) -> &[u8] {
    while let [rest @ .., last] = line
        && last.is_ascii_whitespace()
    {
        line = rest;
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn spec(expected: &str) -> WaitSpec {
        WaitSpec {
            expected: expected.to_string(),
            error_pattern: None,
            ignore: vec![],
            strip: vec![],
            echoes: vec![],
            ignore_echo: true,
            sync_on_echo: false,
            timeout: None,
        }
    }

    fn feed_all(waiter: &mut LineWaiter, lines: &[&str]) -> Option<WaitOutcome> {
        lines.iter().find_map(|line| waiter.feed(line.as_bytes()))
    }

    fn matched(lines: &[&str], matched: &str) -> Option<WaitOutcome> {
        Some(WaitOutcome::Matched {
            lines: lines.iter().map(|l| l.as_bytes().to_vec()).collect(),
            matched: matched.as_bytes().to_vec(),
        })
    }

    #[test]
    fn returns_the_lines_before_the_expected_one_without_terminators() {
        let mut waiter = LineWaiter::new(&spec("OK")).unwrap();

        assert_eq!(
            feed_all(&mut waiter, &["+COPS: 0,0,\"TIM\",7\r\n", "OK\r\n"]),
            matched(&["+COPS: 0,0,\"TIM\",7"], "OK")
        );
    }

    #[test]
    fn the_expected_pattern_must_match_the_whole_line() {
        let mut waiter = LineWaiter::new(&spec("OK")).unwrap();

        assert_eq!(
            feed_all(&mut waiter, &["+CPBR: 1,\"BOOK\"\r\n", "OK\r\n"]),
            matched(&["+CPBR: 1,\"BOOK\""], "OK")
        );
    }

    #[test]
    fn empty_lines_are_skipped() {
        let mut waiter = LineWaiter::new(&spec("OK")).unwrap();

        assert_eq!(
            feed_all(&mut waiter, &["\r\n", "+CSQ: 20,99\r\n", "\r\n", "OK\r\n"]),
            matched(&["+CSQ: 20,99"], "OK")
        );
    }

    #[test]
    fn ignored_lines_are_neither_returned_nor_matched() {
        let mut waiter = LineWaiter::new(&WaitSpec {
            ignore: vec!["uart.*".to_string()],
            ..spec("OK|uart.*")
        })
        .unwrap();

        assert_eq!(
            feed_all(&mut waiter, &["uart:~$ modem at AT\r\n", "OK\r\n"]),
            matched(&[], "OK")
        );
    }

    #[test]
    fn an_error_line_ends_the_wait() {
        let mut waiter = LineWaiter::new(&WaitSpec {
            error_pattern: Some(r"\+CME ERROR: .*|ERROR".to_string()),
            ..spec("OK")
        })
        .unwrap();

        assert_eq!(
            feed_all(&mut waiter, &["+CME ERROR: 10\r\n", "OK\r\n"]),
            Some(WaitOutcome::Failed {
                line: b"+CME ERROR: 10".to_vec()
            })
        );
    }

    #[test]
    fn the_error_pattern_is_checked_before_the_expected_one() {
        let mut waiter = LineWaiter::new(&WaitSpec {
            error_pattern: Some("ERROR".to_string()),
            ..spec(".*")
        })
        .unwrap();

        assert!(matches!(
            waiter.feed(b"ERROR\r\n"),
            Some(WaitOutcome::Failed { .. })
        ));
    }

    #[test]
    fn an_invalid_pattern_names_the_setting() {
        let err = LineWaiter::new(&WaitSpec {
            ignore: vec!["(".to_string()],
            ..spec("OK")
        })
        .err()
        .unwrap();

        assert!(err.starts_with("invalid ignore_msg pattern \"(\""), "{err}");
    }

    #[test]
    fn an_invalid_pattern_is_reported_in_one_line_without_scope_additions() {
        let err = LineWaiter::new(&spec("+CSQ")).err().unwrap();

        assert_eq!(
            err,
            "invalid expected pattern \"+CSQ\": repetition operator missing expression"
        );
    }

    #[test]
    fn with_sync_on_echo_the_lines_before_the_echo_are_dropped() {
        let mut waiter = LineWaiter::new(&WaitSpec {
            echoes: vec![b"AT+CSQ".to_vec()],
            sync_on_echo: true,
            ..spec("OK")
        })
        .unwrap();

        assert_eq!(
            feed_all(
                &mut waiter,
                &[
                    "AT+SLOW\r\r\n",
                    "+SLOW: done\r\n",
                    "OK\r\n",
                    "AT+CSQ\r\r\n",
                    "+CSQ: 20,99\r\n",
                    "OK\r\n",
                ]
            ),
            matched(&["+CSQ: 20,99"], "OK")
        );
    }

    #[test]
    fn with_sync_on_echo_the_echo_is_kept_when_not_ignored() {
        let mut waiter = LineWaiter::new(&WaitSpec {
            echoes: vec![b"AT".to_vec()],
            sync_on_echo: true,
            ignore_echo: false,
            ..spec("OK")
        })
        .unwrap();

        assert_eq!(
            feed_all(&mut waiter, &["+CEREG: 1\r\n", "AT\r\n", "OK\r\n"]),
            matched(&["AT"], "OK")
        );
    }

    #[test]
    fn missed_echo_counts_the_lines_dropped_before_an_echo_that_never_came() {
        let spec = WaitSpec {
            echoes: vec![b"AT+CSQ".to_vec()],
            sync_on_echo: true,
            ..spec("OK")
        };

        let mut waiter = LineWaiter::new(&spec).unwrap();
        assert_eq!(feed_all(&mut waiter, &["+CSQ: 20,99", "OK"]), None);
        assert_eq!(waiter.missed_echo(), 2);

        let mut waiter = LineWaiter::new(&spec).unwrap();
        assert_eq!(
            feed_all(&mut waiter, &["late", "AT+CSQ", "+CSQ: 20,99"]),
            None
        );
        assert_eq!(waiter.missed_echo(), 0);
    }

    #[test]
    fn without_an_echo_to_wait_for_sync_on_echo_changes_nothing() {
        let mut waiter = LineWaiter::new(&WaitSpec {
            sync_on_echo: true,
            ..spec("OK")
        })
        .unwrap();

        assert!(waiter.feed(b"OK\r\n").is_some());
    }

    #[test]
    fn expires_once_the_timeout_has_run_from_the_send() {
        let now = Instant::now();
        let mut waiter = LineWaiter::new(&WaitSpec {
            timeout: Some(Duration::from_millis(200)),
            ..spec("OK")
        })
        .unwrap();

        assert!(!waiter.expired(now + Duration::from_secs(3600)));

        waiter.start(now);
        assert!(!waiter.expired(now + Duration::from_millis(199)));
        assert!(waiter.expired(now + Duration::from_millis(200)));
    }

    #[test]
    fn never_expires_without_a_timeout() {
        let mut waiter = LineWaiter::new(&spec("OK")).unwrap();
        let now = Instant::now();
        waiter.start(now);

        assert!(!waiter.expired(now + Duration::from_secs(3600)));
    }

    #[test]
    fn ansi_escapes_and_strip_patterns_are_removed_before_matching() {
        let mut waiter = LineWaiter::new(&WaitSpec {
            strip: vec![r"uart:~\$ ?".to_string()],
            ..spec("OK")
        })
        .unwrap();

        assert_eq!(
            feed_all(
                &mut waiter,
                &[
                    "\x1b[1;32muart:~$ \x1b[m\r\n",
                    "uart:~$ \x1b[1m+COPS: 0,0,\"TIM\",7\x1b[0m \r\n",
                    "\x1b[mOK\r\n",
                ]
            ),
            matched(&["+COPS: 0,0,\"TIM\",7"], "OK")
        );
    }

    #[test]
    fn the_echo_of_the_message_is_dropped() {
        let mut waiter = LineWaiter::new(&WaitSpec {
            echoes: vec![b"modem at \"AT+CSQ\"".to_vec(), b"AT+CSQ".to_vec()],
            ..spec("OK")
        })
        .unwrap();

        assert_eq!(
            feed_all(
                &mut waiter,
                &[
                    "uart:~$ modem at \"AT+CSQ\"\r\n",
                    "AT+CSQ\r\n",
                    "+CSQ: 20,99\r\n",
                    "OK\r\n"
                ]
            ),
            matched(&["+CSQ: 20,99"], "OK")
        );
    }

    #[test]
    fn a_line_that_only_ends_like_the_message_is_not_an_echo() {
        let mut waiter = LineWaiter::new(&WaitSpec {
            echoes: vec![b"AT".to_vec()],
            ..spec("OK")
        })
        .unwrap();

        assert_eq!(
            feed_all(&mut waiter, &["+QSPN: \"CHAT\"\r\n", "FLAT\r\n", "OK\r\n"]),
            matched(&["+QSPN: \"CHAT\"", "FLAT"], "OK")
        );
    }

    #[test]
    fn a_line_with_a_byte_that_is_not_utf8_still_matches() {
        let mut waiter = LineWaiter::new(&WaitSpec {
            ignore: vec!["uart.*".to_string()],
            ..spec(".*OK")
        })
        .unwrap();

        assert_eq!(waiter.feed(b"uart:\xff\r\n"), None);
        assert_eq!(
            waiter.feed(b"\xfe OK\r\n"),
            Some(WaitOutcome::Matched {
                lines: vec![],
                matched: b"\xfe OK".to_vec()
            })
        );
    }

    #[test]
    fn a_pattern_with_a_non_ascii_literal_still_matches() {
        let mut waiter = LineWaiter::new(&spec("conexão .*")).unwrap();

        assert!(waiter.feed("conexão ok\r\n".as_bytes()).is_some());
    }

    fn queue_with(keys: &[&'static str]) -> WaitQueue<&'static str> {
        let mut queue = WaitQueue::default();
        for key in keys {
            queue.push(
                *key,
                key.as_bytes().to_vec(),
                LineWaiter::new(&WaitSpec {
                    timeout: Some(Duration::from_millis(100)),
                    ignore: vec!["LOG .*".to_string()],
                    ..spec("OK")
                })
                .unwrap(),
            );
        }
        queue
    }

    #[test]
    fn a_queued_call_is_sent_only_after_the_one_before_it_ends() {
        let mut queue = queue_with(&["AT+CSQ", "AT+COPS?"]);
        let now = Instant::now();

        assert_eq!(queue.next_to_send(now), Some(b"AT+CSQ".to_vec()));
        assert_eq!(queue.next_to_send(now), None);

        assert_eq!(queue.feed(b"+CSQ: 20,99\r\n", now), None);
        assert_eq!(
            queue.feed(b"OK\r\n", now),
            Some((
                "AT+CSQ",
                Ok((vec![b"+CSQ: 20,99".to_vec()], b"OK".to_vec()))
            ))
        );

        assert_eq!(queue.next_to_send(now), Some(b"AT+COPS?".to_vec()));
    }

    #[test]
    fn a_line_before_the_send_reaches_no_call() {
        let mut queue = queue_with(&["AT"]);
        let now = Instant::now();

        assert_eq!(queue.feed(b"OK\r\n", now), None);

        queue.next_to_send(now);
        assert!(queue.feed(b"OK\r\n", now).is_some());
    }

    #[test]
    fn an_error_line_ends_the_active_call() {
        let mut queue = WaitQueue::default();
        queue.push(
            "AT+CSQ",
            vec![],
            LineWaiter::new(&WaitSpec {
                error_pattern: Some(r"\+CME ERROR: .*".to_string()),
                ..spec("OK")
            })
            .unwrap(),
        );
        let now = Instant::now();
        queue.next_to_send(now);

        assert_eq!(
            queue.feed(b"+CME ERROR: 10\r\n", now),
            Some((
                "AT+CSQ",
                Err(WaitError::ErrorLine(b"+CME ERROR: 10".to_vec()))
            ))
        );
    }

    #[test]
    fn only_the_sent_call_expires() {
        let mut queue = queue_with(&["first", "second"]);
        let now = Instant::now();
        let later = now + Duration::from_millis(100);

        assert_eq!(queue.expire(later).map(|(key, _)| key), None);

        queue.next_to_send(now);
        assert_eq!(queue.expire(later).map(|(key, _)| key), Some("first"));
        assert_eq!(queue.expire(later).map(|(key, _)| key), None);

        let sent = later + QUIET_AFTER_FAILURE;
        queue.next_to_send(sent);
        assert_eq!(
            queue
                .expire(sent + Duration::from_millis(99))
                .map(|(key, _)| key),
            None
        );
        assert_eq!(
            queue
                .expire(sent + Duration::from_millis(100))
                .map(|(key, _)| key),
            Some("second")
        );
    }

    #[test]
    fn after_a_timeout_the_late_reply_is_dropped_before_the_next_call() {
        let mut queue = queue_with(&["AT+COPS=?", "AT+CSQ"]);
        let now = Instant::now();
        let ms = |ms| now + Duration::from_millis(ms);

        queue.next_to_send(now);
        assert_eq!(queue.expire(ms(100)).map(|(key, _)| key), Some("AT+COPS=?"));
        assert_eq!(queue.next_to_send(ms(100)), None);

        assert_eq!(
            queue.feed(b"+COPS: (2,\"TIM\",\"TIM\",\"72404\",7)\r\n", ms(200)),
            None
        );
        assert_eq!(queue.next_to_send(ms(300)), None);
        assert_eq!(queue.feed(b"OK\r\n", ms(300)), None);

        assert_eq!(queue.next_to_send(ms(300)), Some(b"AT+CSQ".to_vec()));
        assert_eq!(queue.feed(b"+CSQ: 20,99\r\n", ms(310)), None);
        assert_eq!(
            queue.feed(b"OK\r\n", ms(320)),
            Some((
                "AT+CSQ",
                Ok((vec![b"+CSQ: 20,99".to_vec()], b"OK".to_vec()))
            ))
        );
    }

    #[test]
    fn the_next_call_goes_once_the_device_stays_quiet() {
        let mut queue = queue_with(&["AT+COPS=?", "AT+CSQ"]);
        let now = Instant::now();

        queue.next_to_send(now);
        queue.expire(now + Duration::from_millis(100));

        let quiet = now + Duration::from_millis(100) + QUIET_AFTER_FAILURE;
        assert_eq!(queue.next_to_send(quiet - Duration::from_millis(1)), None);
        assert_eq!(queue.next_to_send(quiet), Some(b"AT+CSQ".to_vec()));
    }

    #[test]
    fn ignored_lines_do_not_hold_the_next_call() {
        let mut queue = queue_with(&["AT+COPS=?", "AT+CSQ"]);
        let now = Instant::now();
        let expired = now + Duration::from_millis(100);

        queue.next_to_send(now);
        queue.expire(expired);
        queue.feed(
            b"LOG modem: still searching\r\n",
            expired + Duration::from_millis(250),
        );

        assert_eq!(
            queue.next_to_send(expired + QUIET_AFTER_FAILURE),
            Some(b"AT+CSQ".to_vec())
        );
    }

    #[test]
    fn a_chatty_device_holds_the_next_call_back_for_a_bounded_time() {
        let mut queue = queue_with(&["AT+COPS=?", "AT+CSQ"]);
        let now = Instant::now();
        let expired = now + Duration::from_millis(100);

        queue.next_to_send(now);
        queue.expire(expired);
        let mut at = expired;
        while at < expired + MAX_DRAIN {
            queue.feed(b"+CREG: 2\r\n", at);
            assert_eq!(queue.next_to_send(at), None);
            at += Duration::from_millis(100);
        }

        assert_eq!(
            queue.next_to_send(expired + MAX_DRAIN),
            Some(b"AT+CSQ".to_vec())
        );
    }

    #[test]
    fn cancel_drops_the_matching_calls_and_drains_the_one_sent() {
        let mut queue = queue_with(&["a1", "b1", "a2"]);
        let now = Instant::now();
        queue.next_to_send(now);

        assert_eq!(
            queue.cancel(now, |key| key.starts_with('a')),
            vec!["a1", "a2"]
        );
        assert_eq!(queue.next_to_send(now), None);
        assert_eq!(
            queue.next_to_send(now + QUIET_AFTER_FAILURE),
            Some(b"b1".to_vec())
        );
    }

    #[test]
    fn cancelling_a_call_not_yet_sent_lets_the_next_one_go_at_once() {
        let mut queue = queue_with(&["a1", "b1"]);
        let now = Instant::now();

        assert_eq!(queue.cancel(now, |key| *key == "a1"), vec!["a1"]);
        assert_eq!(queue.next_to_send(now), Some(b"b1".to_vec()));
    }

    #[test]
    fn a_link_drop_ends_only_the_call_that_was_sent() {
        let mut queue = queue_with(&["AT+CSQ", "AT+COPS?"]);

        assert_eq!(queue.abort_active(), None);
        queue.next_to_send(Instant::now());
        assert_eq!(queue.abort_active(), Some("AT+CSQ"));
        assert_eq!(queue.refuse_next(), Some("AT+COPS?"));
        assert_eq!(queue.refuse_next(), None);
    }

    #[test]
    fn only_a_rejected_call_is_not_worth_a_retry() {
        assert!(WaitError::Timeout.retryable());
        assert!(WaitError::ErrorLine(b"ERROR".to_vec()).retryable());
        assert!(!WaitError::Rejected("invalid expected pattern".to_string()).retryable());
    }
}

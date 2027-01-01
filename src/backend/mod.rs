//! The player daemon: owns the audio stream and serves the protocol on a Unix socket. Knows nothing of frontends.

/// Every line the daemon writes, prefixed with the UTC time: its stderr is `noiseman.log` when a frontend started it.
macro_rules! log {
    ($($arg:tt)*) => { eprintln!("{} {}", $crate::backend::utc_now(), format_args!($($arg)*)) };
}
pub(crate) use log;

mod audio;
mod player;
mod saved;

use std::fs::{self, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::platform::{
    self,
    net::{UnixListener, UnixStream},
};
use crate::protocol::{self, Command, Kind, State};
use player::Player;

/// A stalled client must not stall the player thread for longer than this per reply.
const WRITE_TIMEOUT: Duration = Duration::from_millis(200);
/// Far longer than any request; without a limit a client that never ends its line would grow the daemon's memory.
const MAX_REQUEST: u64 = 1024;
/// Longer than the quit fade deadline set in `Player::set_muted`.
const LOCK_WAIT: Duration = Duration::from_secs(1);
/// From the first unsaved change, so a held volume key writes once a second at most.
const SAVE_DELAY: Duration = Duration::from_secs(1);

enum Msg {
    Request(Command, Arc<UnixStream>),
    AudioLost,
    /// A client thread ended, so its watcher (if any) may be gone.
    Closed,
}

/// The kind and volume on disk, and the write that is due for a change to them. A failed write is not retried on a
/// timer, which would wake a muted, idle daemon every `SAVE_DELAY` for as long as the disk refuses. It is retried on
/// the next change to a different value, and on quit, so a change is never dropped while it still differs from what
/// is on disk.
struct Saver {
    saved: (Kind, i32),
    due: Option<Instant>,
    /// The value whose last write failed; no timer is set for it until the value changes.
    failed: Option<(Kind, i32)>,
    failing: bool,
}

impl Saver {
    fn new(saved: (Kind, i32)) -> Saver {
        Saver { saved, due: None, failed: None, failing: false }
    }

    /// Called after every loop iteration with the current kind and volume.
    fn update(&mut self, now: Instant, current: (Kind, i32), write: impl FnOnce((Kind, i32)) -> Result<(), String>) {
        if current == self.saved {
            self.due = None;
            self.failed = None;
        } else if self.due.is_some_and(|t| now >= t) {
            self.write(current, write);
        } else if self.due.is_none() && self.failed != Some(current) {
            self.due = Some(now + SAVE_DELAY);
        }
    }

    /// On quit: writes any change still unsaved at once, whether or not its write failed before.
    fn flush(&mut self, current: (Kind, i32), write: impl FnOnce((Kind, i32)) -> Result<(), String>) {
        if current != self.saved {
            self.write(current, write);
        }
    }

    fn write(&mut self, current: (Kind, i32), write: impl FnOnce((Kind, i32)) -> Result<(), String>) {
        self.due = None;
        match write(current) {
            Ok(()) => {
                self.saved = current;
                self.failed = None;
                self.failing = false;
            }
            Err(e) => {
                if !self.failing {
                    log!("noiseman: cannot save the kind and volume: {e}");
                    self.failing = true;
                }
                self.failed = Some(current);
            }
        }
    }
}

/// Runs the daemon until a `quit` request. Errors only if it cannot start.
pub fn serve(muted: bool) -> Result<(), String> {
    log!("noiseman {} started (protocol {})", env!("CARGO_PKG_VERSION"), protocol::PROTOCOL);
    for why in platform::runtime_dir_rejected() {
        log!("noiseman: {why}");
    }
    let lock_path = protocol::runtime_dir()?.join("noiseman.lock");
    // Never truncated: only its lock matters.
    let lock = platform::open_private(OpenOptions::new().write(true).create(true), &lock_path)
        .map_err(|e| format!("cannot open {}: {e}", lock_path.display()))?;
    // A daemon that just quit holds the lock through its fade-out, after removing its socket.
    let until = Instant::now() + LOCK_WAIT;
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if Instant::now() < until => thread::sleep(Duration::from_millis(20)),
            Err(TryLockError::WouldBlock) => return Err("already running".into()),
            Err(TryLockError::Error(e)) => return Err(format!("cannot lock {}: {e}", lock_path.display())),
        }
    }
    // Holding the lock means any socket file left here is stale.
    let path = protocol::socket_path()?;
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot remove stale {}: {e}", path.display())),
    }
    let listener = UnixListener::bind(&path).map_err(|e| format!("cannot listen on {}: {e}", path.display()))?;
    platform::restrict_to_owner(&path).map_err(|e| format!("cannot restrict {}: {e}", path.display()))?;
    // Leave the starting shell's directory, which the daemon would otherwise keep in use for its whole life (e.g. a
    // drive that then cannot be unmounted). Every path above is absolute.
    if let Some(Err(e)) = path.parent().map(std::env::set_current_dir) {
        log!("noiseman: cannot leave the starting directory: {e}");
    }

    let (tx, rx) = mpsc::channel();
    let accept_tx = tx.clone();
    thread::spawn(move || accept(listener, accept_tx));
    let on_lost = move || {
        if tx.send(Msg::AudioLost).is_err() {
            log!("noiseman: audio lost after the player stopped");
        }
    };
    let loaded = saved::load();
    let mut player = Player::new(Arc::new(on_lost), loaded, muted);
    let mut saver = Saver::new(loaded);
    let mut watchers: Vec<Arc<UnixStream>> = Vec::new();
    let mut last = player.state();

    loop {
        let msg = match [player.deadline(), saver.due].into_iter().flatten().min() {
            Some(t) => rx.recv_timeout(t.saturating_duration_since(Instant::now())),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match msg {
            Ok(Msg::Request(cmd, client)) => {
                player.apply(cmd);
                let reply = player.state();
                if let Err(e) = send(&client, &reply) {
                    log!("noiseman: cannot reply to client: {e}");
                } else if cmd == Command::Watch {
                    watchers.push(client);
                }
                if cmd == Command::Quit {
                    break;
                }
            }
            Ok(Msg::AudioLost) => player.audio_lost(),
            // Sent after the thread's own handle is dropped, so only the watcher list can still hold the stream.
            Ok(Msg::Closed) => watchers.retain(|w| Arc::strong_count(w) > 1),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                log!("noiseman: listener thread gone, stopping");
                break;
            }
        }
        let now = Instant::now();
        player.tick(now);
        let state = player.state();
        saver.update(now, (state.kind, state.vol), saved::save);
        if state != last {
            watchers.retain(|w| send(w, &state).is_ok());
            last = state;
        }
    }
    saver.flush((last.kind, last.vol), saved::save);
    if let Err(e) = fs::remove_file(&path) {
        log!("noiseman: cannot remove {}: {e}", path.display());
    }
    // Quit muted the player: let it fade instead of cutting the stream mid-buffer.
    if let Some(t) = player.deadline() {
        thread::sleep(t.saturating_duration_since(Instant::now()));
    }
    Ok(())
}

/// One write per line, so lines from different threads never interleave. A client that cannot
/// take a reply is disconnected, so it sees EOF instead of silently missing states.
fn send(client: &UnixStream, state: &State) -> io::Result<()> {
    let result = (&*client).write_all(format!("{state}\n").as_bytes());
    if result.is_err() {
        // Already failing; the shutdown error adds nothing.
        let _ = client.shutdown(Shutdown::Both);
    }
    result
}

pub(crate) fn utc_now() -> String {
    utc(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()))
}

/// Seconds since the Unix epoch as `YYYY-MM-DDThh:mm:ssZ`, by Howard Hinnant's days-to-civil algorithm.
fn utc(secs: u64) -> String {
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let (era, doe) = ((days + 719_468) / 146_097, (days + 719_468) % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = era * 400 + yoe + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem / 60 % 60, rem % 60)
}

fn accept(listener: UnixListener, tx: Sender<Msg>) {
    for conn in listener.incoming() {
        match conn {
            Ok(stream) => {
                let tx = tx.clone();
                // Not `thread::spawn`, whose panic would abort the daemon; the client sees EOF instead.
                if let Err(e) = thread::Builder::new().spawn(move || serve_client(stream, tx)) {
                    log!("noiseman: cannot start a client thread: {e}");
                }
            }
            Err(e) => {
                log!("noiseman: cannot accept client: {e}");
                // Errors like EMFILE persist; do not spin on them.
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn serve_client(stream: UnixStream, tx: Sender<Msg>) {
    session(stream, &tx);
    let _ = tx.send(Msg::Closed);
}

fn session(stream: UnixStream, tx: &Sender<Msg>) {
    if let Err(e) = stream.set_write_timeout(Some(WRITE_TIMEOUT)) {
        log!("noiseman: cannot set client write timeout: {e}");
        return;
    }
    let stream = Arc::new(stream);
    let mut requests = BufReader::new(&*stream);
    loop {
        let mut line = String::new();
        match requests.by_ref().take(MAX_REQUEST).read_line(&mut line) {
            Ok(0) => return,
            Ok(n) if n as u64 == MAX_REQUEST && !line.ends_with('\n') => {
                log!("noiseman: disconnecting a client: request over {MAX_REQUEST} bytes");
                // Not only by dropping it: a watcher's stream is also held by the player loop.
                if let Err(e) = stream.shutdown(Shutdown::Both) {
                    log!("noiseman: cannot disconnect it: {e}");
                }
                return;
            }
            Ok(_) => {}
            // A client that exits with unread replies resets instead of closing.
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => return,
            Err(e) => {
                log!("noiseman: cannot read from client: {e}");
                return;
            }
        }
        // `protocol` needs no player state, so it is answered here, like a parse error.
        let reply = match Command::parse(&line) {
            Ok(Command::Protocol) => protocol::protocol_reply(),
            Ok(cmd) => {
                if tx.send(Msg::Request(cmd, stream.clone())).is_err() {
                    return;
                }
                continue;
            }
            Err(e) => format!("err {e}"),
        };
        if let Err(e) = (&*stream).write_all(format!("{reply}\n").as_bytes()) {
            log!("noiseman: cannot reply to client: {e}");
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_save_is_not_retried_on_a_timer() {
        let t0 = Instant::now();
        let mut s = Saver::new((Kind::Brown, 50));
        let change = (Kind::Pink, 50);
        s.update(t0, change, |_| panic!("written before the delay"));
        assert_eq!(s.due, Some(t0 + SAVE_DELAY));
        let t1 = t0 + SAVE_DELAY;
        s.update(t1, change, |_| Err("disk full".into()));
        assert_eq!(s.saved, (Kind::Brown, 50), "a failed write must not count as saved");
        assert_eq!(s.due, None, "no deadline while the same value keeps failing");
        // A persistently failing save schedules no wakeups: the loop's deadline stays empty, so a muted idle daemon
        // sleeps. Any timer retry would call `write` here and panic.
        for k in 1..=1000 {
            s.update(t1 + SAVE_DELAY * k, change, |_| panic!("retried on a timer"));
            assert_eq!(s.due, None);
        }
        // A different value is a new change: it gets its own delay, then its own write.
        let other = (Kind::Pink, 40);
        let t2 = t1 + SAVE_DELAY * 1001;
        s.update(t2, other, |_| panic!("not due"));
        assert_eq!(s.due, Some(t2 + SAVE_DELAY));
        // Quit writes a still-pending change even though no retry was scheduled for it.
        let mut written = None;
        s.flush(change, |kv| {
            written = Some(kv);
            Ok(())
        });
        assert_eq!(written, Some(change));
        assert_eq!((s.saved, s.due), (change, None));
    }

    #[test]
    fn quit_retries_a_failed_save_once() {
        let change = (Kind::Pink, 50);
        let mut s = Saver::new((Kind::Brown, 50));
        s.failed = Some(change);
        s.failing = true;
        let mut attempts = 0;
        s.flush(change, |_| {
            attempts += 1;
            Err("still full".into())
        });
        assert_eq!(attempts, 1);
        assert_eq!(s.saved, (Kind::Brown, 50));
    }

    #[test]
    fn change_back_to_saved_cancels_the_write() {
        let t0 = Instant::now();
        let mut s = Saver::new((Kind::Brown, 50));
        s.update(t0, (Kind::Pink, 50), |_| panic!("not due"));
        s.update(t0, (Kind::Brown, 50), |_| panic!("nothing to write"));
        assert_eq!(s.due, None);
    }

    #[test]
    fn utc() {
        assert_eq!(super::utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(super::utc(946_684_799), "1999-12-31T23:59:59Z");
        assert_eq!(super::utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(super::utc(1_795_630_473), "2026-11-25T18:14:33Z");
        assert_eq!(super::utc(4_107_542_399), "2100-02-28T23:59:59Z");
        assert_eq!(super::utc(4_107_542_400), "2100-03-01T00:00:00Z");
    }
}

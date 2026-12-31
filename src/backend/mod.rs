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
use crate::protocol::{self, Command, State};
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
    let mut saved = saved::load();
    let mut player = Player::new(Arc::new(on_lost), saved, muted);
    let mut watchers: Vec<Arc<UnixStream>> = Vec::new();
    let mut last = player.state();
    let mut save_at: Option<Instant> = None;
    let mut save_failed = false;
    let mut save = |kind_vol| match saved::save(kind_vol) {
        Ok(()) => save_failed = false,
        Err(e) if !save_failed => {
            log!("noiseman: cannot save the kind and volume: {e}");
            save_failed = true;
        }
        Err(_) => {}
    };

    loop {
        let msg = match [player.deadline(), save_at].into_iter().flatten().min() {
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
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                log!("noiseman: listener thread gone, stopping");
                break;
            }
        }
        let now = Instant::now();
        player.tick(now);
        let state = player.state();
        if (state.kind, state.vol) == saved {
            save_at = None;
        } else if save_at.is_some_and(|t| now >= t) {
            saved = (state.kind, state.vol);
            save(saved);
            save_at = None;
        } else if save_at.is_none() {
            save_at = Some(now + SAVE_DELAY);
        }
        if state != last {
            watchers.retain(|w| send(w, &state).is_ok());
            last = state;
        }
    }
    if save_at.is_some() {
        save((last.kind, last.vol));
    }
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

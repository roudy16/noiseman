use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{self, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::platform::{self, net::UnixStream};
use crate::protocol::{self, Command, State};

const START_TIMEOUT: Duration = Duration::from_secs(3);
/// For one request and its reply. Generous, because the player opens the audio device before it answers `unmute`, and
/// before it answers anything just after starting; connecting to PulseAudio alone may take 2 s.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// A connection to the player daemon. The halves are public so a frontend can wait for
/// pushed states on one thread while sending from another.
pub struct Client {
    pub sender: Sender,
    pub receiver: Receiver,
    /// Set when the daemon that was already running speaks an incompatible protocol.
    pub warning: Option<String>,
    /// This connection started the daemon, which plays from the start.
    pub started: bool,
}

pub const NOT_RUNNING: &str = "not running";

pub struct Sender(UnixStream);

pub struct Receiver(BufReader<UnixStream>);

impl Client {
    /// Connects to the running daemon; with `autostart`, starts one first if none is running.
    pub fn connect(autostart: bool) -> Result<Client, String> {
        let path = protocol::socket_path()?;
        let (stream, started) = match UnixStream::connect(&path) {
            Ok(s) => (s, false),
            Err(_) if autostart => (start_daemon()?, true),
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
                return Err(NOT_RUNNING.into());
            }
            Err(e) => return Err(format!("cannot connect to {}: {e}", path.display())),
        };
        let mut client = Client::over(stream, started, REPLY_TIMEOUT)?;
        // One we just started runs this binary.
        if !started {
            client.warning = protocol_warning(protocol::parse_protocol(&client.daemon_protocol()?));
        }
        Ok(client)
    }

    fn over(stream: UnixStream, started: bool, timeout: Duration) -> Result<Client, String> {
        stream
            .set_read_timeout(Some(timeout))
            .and_then(|()| stream.set_write_timeout(Some(timeout)))
            .map_err(|e| format!("cannot set socket timeouts: {e}"))?;
        let writer = stream.try_clone().map_err(|e| format!("cannot clone socket: {e}"))?;
        Ok(Client { sender: Sender(writer), receiver: Receiver(BufReader::new(stream)), warning: None, started })
    }

    fn daemon_protocol(&mut self) -> Result<String, String> {
        self.sender.send(Command::Protocol)?;
        self.receiver.line()?.ok_or_else(|| "daemon closed the connection".into())
    }

    pub fn request(&mut self, cmd: Command) -> Result<State, String> {
        self.sender.send(cmd)?;
        self.receiver.recv()?.ok_or("daemon closed the connection")?
    }

    /// Subscribes to pushed states and returns the current one. From here on reads wait as long as it takes: the
    /// daemon is silent until something changes.
    pub fn watch(&mut self) -> Result<State, String> {
        let state = self.request(Command::Watch)?;
        self.receiver.0.get_ref().set_read_timeout(None).map_err(|e| format!("cannot clear the read timeout: {e}"))?;
        Ok(state)
    }
}

impl Sender {
    pub fn send(&mut self, cmd: Command) -> Result<(), String> {
        writeln!(self.0, "{cmd}").map_err(|e| format!("cannot send {cmd}: {e}"))
    }
}

impl Receiver {
    /// The next reply or pushed state (`Err` inside for an `err` line); `Ok(None)` once the daemon has gone.
    pub fn recv(&mut self) -> Result<Option<Result<State, String>>, String> {
        Ok(self.line()?.map(|l| State::parse(&l)))
    }

    fn line(&mut self) -> Result<Option<String>, String> {
        let mut line = String::new();
        match self.0.read_line(&mut line) {
            Ok(0) => Ok(None),
            Ok(_) => Ok(Some(line.trim_end().to_owned())),
            // Unix reports a timeout as WouldBlock, Windows as TimedOut.
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                Err("the player is not responding".into())
            }
            Err(e) => Err(format!("cannot read from daemon: {e}")),
        }
    }
}

/// Short enough for the GUI's error line (34 characters).
fn protocol_warning(theirs: &str) -> Option<String> {
    (!protocol::compatible(theirs, protocol::PROTOCOL)).then(|| "incompatible player: noiseman stop".into())
}

/// Starts `noiseman daemon` detached (it outlives the terminal), logging to the runtime dir.
fn start_daemon() -> Result<UnixStream, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find own executable: {e}"))?;
    let log_path = protocol::runtime_dir()?.join("noiseman.log");
    let log = platform::open_private(OpenOptions::new().create(true).append(true), &log_path)
        .map_err(|e| format!("cannot open {}: {e}", log_path.display()))?;
    let mut cmd = process::Command::new(exe);
    cmd.arg("daemon").stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
    let mut child = platform::spawn_detached(&mut cmd).map_err(|e| format!("cannot start daemon: {e}"))?;
    // Reaped on a thread so it never lingers as a zombie under a long-running frontend.
    thread::spawn(move || child.wait());
    let path = protocol::socket_path()?;
    let until = Instant::now() + START_TIMEOUT;
    // If another frontend started a daemon at the same moment, ours exits and theirs answers here.
    loop {
        match UnixStream::connect(&path) {
            Ok(s) => return Ok(s),
            Err(e) if Instant::now() >= until => {
                return Err(format!("daemon did not start ({e}); see {}", log_path.display()));
            }
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warns_on_incompatible_protocol() {
        assert_eq!(protocol_warning(protocol::PROTOCOL), None);
        assert!(protocol_warning("99.0.0").is_some_and(|w| w.chars().count() <= 34));
    }

    #[test]
    fn silent_daemon_times_out_until_watching() {
        let dir = std::env::temp_dir().join(format!("nsm-client-{}", process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s");
        let listener = platform::net::UnixListener::bind(&path).unwrap();
        let timeout = Duration::from_millis(100);
        let mut client = Client::over(UnixStream::connect(&path).unwrap(), false, timeout).unwrap();
        let mut daemon = listener.incoming().next().unwrap().unwrap();
        assert_eq!(client.request(Command::Status), Err("the player is not responding".into()));

        daemon.write_all(b"state brown 50 muted\n").unwrap();
        client.watch().unwrap();
        let push = thread::spawn(move || {
            thread::sleep(4 * timeout);
            daemon.write_all(b"state pink 50 muted\n").unwrap();
        });
        let pushed = client.receiver.recv().unwrap().unwrap().unwrap();
        assert_eq!(pushed.kind, protocol::Kind::Pink);
        push.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}

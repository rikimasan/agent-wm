//! The Linux side of a Mac's desktops. On a Mac the desktops run in a Linux system the harness
//! starts (see `vm`), and that system runs this same harness: the Mac forwards the commands that
//! start and stop desktops, and reaches each desktop through a link to its port. systemd owns
//! both listening sockets (vm/guest.nix): it starts one `guest control` per command, with the
//! connection as its standard input, and hands the links' listening socket to one long-running
//! `guest link`, because links are opened far too often to start a program for each.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

/// Commands the Mac may run here. Everything else is refused.
const FORWARDED: [&str; 2] = ["open", "wm"];
/// The longest request line accepted.
const MAX_REQUEST: u64 = 64 * 1024;

/// True in the Linux system a Mac's desktops run in.
pub fn in_guest() -> bool {
    std::env::var("AGENT_HARNESS_IN_VM").is_ok_and(|v| v == "1")
}

/// Answers one request: a line `{"argv": [...]}`, with `"stdin": "..."` if the command is to be
/// given input, answered with a line `{"code": n, "stdout": "...", "stderr": "..."}`.
pub fn serve_control(input: impl Read, mut output: impl Write) -> Result<(), String> {
    let mut line = String::new();
    BufReader::new(input.take(MAX_REQUEST))
        .read_line(&mut line)
        .map_err(|e| format!("reading the request: {e}"))?;
    let reply = match control_argv(&line) {
        Ok((argv, stdin)) => run_forwarded(&argv, stdin.as_deref()),
        Err(e) => json!({ "code": 2, "stdout": "", "stderr": e }),
    };
    writeln!(output, "{reply}").map_err(|e| format!("writing the reply: {e}"))
}

fn control_argv(line: &str) -> Result<(Vec<String>, Option<String>), String> {
    let req: Value = serde_json::from_str(line).map_err(|e| format!("request is not JSON: {e}"))?;
    let argv: Vec<String> = req["argv"]
        .as_array()
        .and_then(|a| a.iter().map(|v| v.as_str().map(String::from)).collect())
        .ok_or("request needs \"argv\": a list of strings")?;
    let stdin = req["stdin"].as_str().map(String::from);
    match argv.first().map(String::as_str) {
        Some("ping" | "poweroff" | "load-image" | "mount-shared" | "unmount-shared") => Ok((argv, stdin)),
        Some(cmd) if FORWARDED.contains(&cmd) => Ok((argv, stdin)),
        other => Err(format!("not a command the guest runs: {}", other.unwrap_or("(none)"))),
    }
}

fn run_forwarded(argv: &[String], stdin: Option<&str>) -> Value {
    let mut cmd = match argv[0].as_str() {
        "ping" => return json!({ "code": 0, "stdout": "", "stderr": "" }),
        "poweroff" => {
            let mut c = Command::new("systemctl");
            c.args(["poweroff", "--no-block"]);
            c
        }
        "mount-shared" => return mount_shared(&argv[1..]),
        "unmount-shared" => return unmount_shared(&argv[1..]),
        "load-image" => {
            let mut c = Command::new("docker");
            c.args(["load", "-i"]).args(&argv[1..]);
            c
        }
        _ => {
            let exe = match std::env::current_exe() {
                Ok(exe) => exe,
                Err(e) => return json!({ "code": 1, "stdout": "", "stderr": format!("no path to the harness: {e}") }),
            };
            let mut c = Command::new(exe);
            c.args(argv);
            c
        }
    };
    let ran = cmd
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
                // A command that stops reading early is not a failure of this one.
                let _ = pipe.write_all(text.as_bytes());
            }
            child.wait_with_output()
        });
    match ran {
        Ok(out) => json!({
            "code": out.status.code().unwrap_or(1),
            "stdout": String::from_utf8_lossy(&out.stdout),
            "stderr": String::from_utf8_lossy(&out.stderr),
        }),
        Err(e) => json!({ "code": 1, "stdout": "", "stderr": format!("could not run {}: {e}", argv[0]) }),
    }
}

fn refused(why: String) -> Value {
    json!({ "code": 2, "stdout": "", "stderr": why })
}

fn ran(cmd: &mut Command) -> Value {
    match cmd.output() {
        Ok(out) => json!({ "code": out.status.code().unwrap_or(1), "stdout": "", "stderr": String::from_utf8_lossy(&out.stderr) }),
        Err(e) => refused(format!("could not run {:?}: {e}", cmd.get_program())),
    }
}

/// The kind of file system mounted exactly at `path`, if one is.
fn mounted_at(path: &str) -> Option<String> {
    let out = Command::new("findmnt").args(["-n", "-o", "FSTYPE", "--mountpoint", path]).output().ok()?;
    let kind = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !kind.is_empty()).then_some(kind)
}

/// `mount-shared <tag> <path>`: puts a folder the Mac shares (one per tag, `mac0`, `mac1`, ...)
/// at the path it has on the Mac.
fn mount_shared(args: &[String]) -> Value {
    let [tag, path] = args else { return refused("mount-shared takes a tag and a path".into()) };
    let number = tag.strip_prefix("mac").filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    if number.is_none() {
        return refused(format!("not a shared folder's tag: {tag}"));
    }
    let at = std::path::Path::new(path);
    if !at.is_absolute() || at.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return refused(format!("not a path to mount at: {path}"));
    }
    if mounted_at(path).is_some() {
        return json!({ "code": 0, "stdout": "", "stderr": "" });
    }
    if let Err(e) = std::fs::create_dir_all(at) {
        return refused(format!("creating {path}: {e}"));
    }
    ran(Command::new("mount").args(["-t", "virtiofs", tag, path]))
}

/// `unmount-shared <path>`: lets go of a folder `mount-shared` put there, and of nothing else.
fn unmount_shared(args: &[String]) -> Value {
    let [path] = args else { return refused("unmount-shared takes a path".into()) };
    match mounted_at(path).as_deref() {
        None => json!({ "code": 0, "stdout": "", "stderr": "" }),
        Some("virtiofs") => ran(Command::new("umount").arg(path)),
        Some(other) => refused(format!("{path} is not a folder the Mac shares (it is {other})")),
    }
}

/// Serves links on the listening socket systemd passed (descriptor 3), one thread each, forever.
pub fn serve_links() -> Result<(), String> {
    use std::os::fd::FromRawFd;
    const PASSED: i32 = 3;
    if std::env::var("LISTEN_FDS").ok().as_deref() != Some("1") {
        return Err("guest link is started by systemd with its listening socket (LISTEN_FDS=1)".into());
    }
    loop {
        // SAFETY: plain accept on a descriptor this process was started with; the addresses are
        // not asked for. std's listeners cannot be used: they only take sockets of their own kind.
        let fd = unsafe { libc::accept(PASSED, std::ptr::null_mut(), std::ptr::null_mut()) };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            match err.kind() {
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::ConnectionAborted => continue,
                _ => return Err(format!("accepting a link: {err}")),
            }
        }
        // SAFETY: `fd` was just returned by accept and belongs to nothing else. Whatever kind of
        // socket it is, it is only read, written and shut down, which every stream socket does.
        let conn = unsafe { UnixStream::from_raw_fd(fd) };
        std::thread::spawn(move || {
            if let Err(e) = serve_link(conn) {
                eprintln!("{e}");
            }
        });
    }
}

/// Joins a connection to one of this system's own ports. The connection starts with the port
/// number and a newline; every byte after that passes through unchanged in both directions.
pub fn serve_link(conn: UnixStream) -> Result<(), String> {
    let port = link_port(&conn)?;
    let desk = TcpStream::connect(("127.0.0.1", port)).map_err(|e| format!("nothing answers on port {port}: {e}"))?;
    let _ = desk.set_nodelay(true);
    let (conn_in, desk_in) = (
        conn.try_clone().map_err(|e| e.to_string())?,
        desk.try_clone().map_err(|e| e.to_string())?,
    );
    let up = std::thread::spawn(move || {
        let sent = relay(&conn_in, &desk_in);
        let _ = desk_in.shutdown(Shutdown::Write);
        sent
    });
    let back = relay(&desk, &conn);
    // The desktop has said all it will, so the link is over in both directions. Ending only the
    // sending side is not enough: across the virtual machine's socket device that sometimes
    // never reaches the Mac (seen as 1 or 2 requests in 100 waiting until they time out).
    let _ = conn.shutdown(Shutdown::Both);
    let sent = up.join().map_err(|_| "the link's sending side panicked")?;
    sent.and(back).map_err(|e| format!("link to port {port}: {e}"))
}

/// Copies until `from` ends. Plain reads and writes: the connection from the Mac is not a kind
/// of socket the kernel's faster copying paths (which `std::io::copy` picks) can be trusted on.
fn relay(mut from: impl Read, mut to: impl Write) -> std::io::Result<()> {
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        match from.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) => to.write_all(&chunk[..n])?,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            // The other side going away is how a link normally ends.
            Err(e) if matches!(e.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
}

/// Reads the port line one byte at a time, so nothing that follows it is taken.
fn link_port(mut conn: &UnixStream) -> Result<u16, String> {
    let mut digits = String::new();
    let mut byte = [0u8; 1];
    loop {
        conn.read_exact(&mut byte).map_err(|e| format!("reading the port: {e}"))?;
        match byte[0] {
            b'\n' => break,
            b @ b'0'..=b'9' if digits.len() < 5 => digits.push(b as char),
            _ => return Err("a link starts with a port number and a newline".into()),
        }
    }
    digits.parse().map_err(|_| format!("not a port: {digits}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn control(request: &str) -> Value {
        let mut out = Vec::new();
        serve_control(request.as_bytes(), &mut out).unwrap();
        serde_json::from_slice(&out).unwrap()
    }

    #[test]
    fn control_answers_a_ping_and_refuses_what_it_does_not_run() {
        assert_eq!(control("{\"argv\":[\"ping\"]}\n")["code"], 0);
        let refused = control("{\"argv\":[\"sh\",\"-c\",\"id\"]}\n");
        assert_eq!(refused["code"], 2);
        assert!(refused["stderr"].as_str().unwrap().contains("not a command"));
        assert_eq!(control("not json\n")["code"], 2);
        assert_eq!(control("{\"argv\":[]}\n")["code"], 2);
        assert_eq!(control("{\"argv\":[\"mount-shared\",\"mac\",\"/a\"]}\n")["code"], 2);
        assert_eq!(control("{\"argv\":[\"mount-shared\",\"mac0\",\"/a/../etc\"]}\n")["code"], 2);
        assert_eq!(control("{\"argv\":[\"mount-shared\",\"mac0\",\"relative\"]}\n")["code"], 2);
    }

    #[test]
    fn a_link_carries_bytes_both_ways_to_the_port_it_names() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let echo = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut got = [0u8; 5];
            s.read_exact(&mut got).unwrap();
            s.write_all(&got.map(|b| b.to_ascii_uppercase())).unwrap();
        });
        let (mut mac, guest) = UnixStream::pair().unwrap();
        let link = std::thread::spawn(move || serve_link(guest));
        // The port line and the first bytes arrive together: none of the bytes may be lost.
        mac.write_all(format!("{port}\nhello").as_bytes()).unwrap();
        let mut back = [0u8; 5];
        mac.read_exact(&mut back).unwrap();
        assert_eq!(&back, b"HELLO");
        drop(mac);
        echo.join().unwrap();
        link.join().unwrap().unwrap();
    }

    #[test]
    fn a_link_refuses_anything_but_a_port() {
        let (mut mac, guest) = UnixStream::pair().unwrap();
        mac.write_all(b"GET / HTTP/1.1\r\n").unwrap();
        assert!(serve_link(guest).is_err());
    }
}

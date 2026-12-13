//! The control protocol: one TCP connection per command. The client sends ONE line (the
//! command), the relay answers ONE line of JSON and closes. `{"ok":true,…}` or
//! `{"ok":false,"error":"…"}`.

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::time::Duration;

/// The longest command line read.
pub const MAX_COMMAND: usize = 256;
/// How long either end waits for the other.
pub const TIMEOUT: Duration = Duration::from_secs(5);

/// Serve one control connection: read a line, answer with `execute`'s line, close.
pub fn serve(mut stream: TcpStream, execute: impl FnOnce(&str) -> String) -> io::Result<()> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let answer = match read_command(&mut stream) {
        Ok(command) => execute(command.trim()),
        Err(e) => error_json(&format!("cannot read the command: {e}")),
    };
    stream.write_all(answer.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    let _ = stream.shutdown(Shutdown::Write);
    Ok(())
}

/// Up to the first newline (or the end of the stream).
fn read_command(stream: &mut TcpStream) -> io::Result<String> {
    let mut line = Vec::new();
    let mut buffer = [0u8; 64];
    loop {
        let count = match stream.read(&mut buffer) {
            Ok(count) => count,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if count == 0 {
            break;
        }
        line.extend_from_slice(&buffer[..count]);
        if let Some(end) = line.iter().position(|&b| b == b'\n') {
            line.truncate(end);
            break;
        }
        if line.len() > MAX_COMMAND {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("longer than {MAX_COMMAND} bytes"),
            ));
        }
    }
    String::from_utf8(line)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not UTF-8 text"))
}

/// `ctl`: send one command to the relay at `control`, return its answer line.
pub fn send(control: SocketAddr, command: &str, timeout: Duration) -> io::Result<String> {
    let mut stream = TcpStream::connect_timeout(&control, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    stream.write_all(command.as_bytes())?;
    stream.write_all(b"\n")?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    let answer = answer.trim_end();
    if answer.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the relay closed the connection without an answer",
        ));
    }
    Ok(answer.to_owned())
}

/// Whether an answer line says the command was done.
pub fn answer_is_ok(answer: &str) -> bool {
    answer.starts_with("{\"ok\":true")
}

/// `{"ok":false,"error":"<text>"}`
pub fn error_json(text: &str) -> String {
    format!("{{\"ok\":false,\"error\":{}}}", json_string(text))
}

/// `text` as a JSON string literal, quotes included.
pub fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_strings_are_escaped() {
        assert_eq!(json_string("plain"), "\"plain\"");
        assert_eq!(
            json_string("a\"b\\c\nd\u{1}е"),
            "\"a\\\"b\\\\c\\nd\\u0001е\""
        );
        assert_eq!(
            error_json("unknown command \"x\""),
            "{\"ok\":false,\"error\":\"unknown command \\\"x\\\"\"}"
        );
        assert!(answer_is_ok("{\"ok\":true,\"mode\":\"pass\"}"));
        assert!(!answer_is_ok(&error_json("no")));
    }
}

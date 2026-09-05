//! Private stdin/stdout protocol, not a network service or public control port.
use serde::{Deserialize, Serialize};
use std::io::{BufRead, Read, Write};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;

pub const PREFIX: &str = "@orc-preview ";
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Session {
        output: String,
        cache: String,
    },
    Site {
        name: String,
        framework: String,
        port: u16,
    },
    Status {
        name: String,
        state: String,
    },
    Ready,
    Log {
        site: String,
        text: String,
    },
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Control {
    Stop,
    Start { site: String },
    Refresh { site: String },
    StopSite { site: String },
}

pub fn emit(event: Event) {
    if let Ok(json) = serde_json::to_string(&event) {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{PREFIX}{json}");
        let _ = out.flush();
    }
}

pub fn input(stop: Arc<AtomicBool>) -> mpsc::Receiver<Control> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            match line
                .ok()
                .and_then(|line| serde_json::from_str::<Control>(&line).ok())
            {
                Some(Control::Stop) => {
                    stop.store(true, Ordering::SeqCst);
                    break;
                }
                Some(command) => {
                    if tx.send(command).is_err() {
                        break;
                    }
                }
                None => eprintln!("Ignored malformed GUI control message."),
            }
        }
        // A vanished GUI closes stdin: do not leave the coordinator alive.
        stop.store(true, Ordering::SeqCst);
    });
    rx
}

/// Bounded lines also handle carriage-return progress output and non-UTF8 tools.
pub fn lines(reader: impl Read, mut on_line: impl FnMut(String)) {
    let mut reader = reader;
    let mut chunk = [0; 4096];
    let mut line = Vec::new();
    while let Ok(count) = reader.read(&mut chunk) {
        if count == 0 {
            break;
        }
        for &byte in &chunk[..count] {
            if byte == b'\n' || byte == b'\r' || line.len() == 16_384 {
                if !line.is_empty() {
                    on_line(String::from_utf8_lossy(&line).into_owned());
                    line.clear();
                }
                if byte == b'\n' || byte == b'\r' {
                    continue;
                }
            }
            line.push(byte);
        }
    }
    if !line.is_empty() {
        on_line(String::from_utf8_lossy(&line).into_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn controls_round_trip_without_shell_parsing() {
        let text = serde_json::to_string(&Control::Refresh {
            site: "docs with spaces".into(),
        })
        .unwrap();
        assert!(
            matches!(serde_json::from_str(&text).unwrap(), Control::Refresh { site } if site == "docs with spaces")
        );
    }
    #[test]
    fn bounds_progress_and_long_lines() {
        let input = format!("first\rsecond\n{}tail", "x".repeat(40_000));
        let mut output = Vec::new();
        lines(input.as_bytes(), |line| output.push(line));
        assert_eq!(output[0], "first");
        assert_eq!(output[1], "second");
        assert!(output.iter().all(|line| line.len() <= 16_384));
        assert!(output.last().unwrap().ends_with("tail"));
    }
}

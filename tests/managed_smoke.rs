//! Opt-in real renderer/Bun smoke test; never starts the user's actual sites.
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Fixture {
    path: PathBuf,
    child: Option<Child>,
    input: Option<ChildStdin>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.input.take();
        if let Some(child) = &mut self.child {
            let end = Instant::now() + Duration::from_secs(10);
            while child.try_wait().ok().flatten().is_none() && Instant::now() < end {
                thread::sleep(Duration::from_millis(40));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        // Only the unique directory this test created, never an ORC checkout.
        let _ = fs::remove_dir_all(&self.path);
    }
}
fn response(port: u16) -> Option<String> {
    let mut stream =
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(100))
            .ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    Some(response)
}
fn wait(mut check: impl FnMut() -> bool, logs: &Arc<Mutex<Vec<String>>>) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while !check() {
        assert!(
            Instant::now() < deadline,
            "smoke timeout:\n{}",
            logs.lock().unwrap().join("\n")
        );
        thread::sleep(Duration::from_millis(100));
    }
}
#[test]
#[ignore = "Requires ORC_TEST_RUNTIME pointing at an existing GenerateConfig.fsx, .NET, Bun and PowerShell"]
fn real_renderer_refresh_stop_start_and_gui_disconnect() {
    let runtime = PathBuf::from(std::env::var("ORC_TEST_RUNTIME").expect("set ORC_TEST_RUNTIME"));
    assert!(runtime.is_file());
    let path = std::env::temp_dir().join(format!(
        "preview-gui-smoke-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&path).unwrap();
    let mut fixture = Fixture {
        path,
        child: None,
        input: None,
    };
    let source = fixture.path.join("sample");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("index.html"), "<h1>first</h1>").unwrap();
    fs::write(
        source.join("package.json"),
        r#"{"name":"preview-smoke","scripts":{"dev":"bun run server.js"}}"#,
    )
    .unwrap();
    fs::write(
        source.join("server.js"),
        r#"
const port = Number(process.argv[process.argv.indexOf("--port")+1]);
Bun.serve({port, hostname:"127.0.0.1", async fetch() {
 return new Response(process.pid+":"+await Bun.file("index.html").text());
}});
console.log("smoke server ready",process.pid);
"#,
    )
    .unwrap();
    let port = TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    // Windows ships powershell.exe; other platforms use the same portable default
    // the settings file documents. Override for a machine with a different install.
    let powershell = std::env::var("ORC_TEST_POWERSHELL").unwrap_or_else(|_| {
        if cfg!(windows) {
            "powershell.exe".to_owned()
        } else {
            "pwsh".to_owned()
        }
    });
    let mut command = Command::new(env!("CARGO_BIN_EXE_orc-preview"));
    command
        .arg("--managed")
        .arg("--single-dir")
        .arg(&source)
        .arg("--runtime-dir")
        .arg(&runtime)
        .args(["--ports", &port.to_string(), "--powershell", &powershell])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut child = command.spawn().unwrap();
    let logs = Arc::new(Mutex::new(Vec::new()));
    for pipe in [
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .flatten()
    {
        let logs = logs.clone();
        thread::spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                logs.lock().unwrap().push(line);
            }
        });
    }
    fixture.input = child.stdin.take();
    fixture.child = Some(child);
    fixture.input.as_mut().unwrap().write_all(b"run\n").unwrap();
    wait(
        || response(port).is_some_and(|r| r.contains("<h1>first</h1>")),
        &logs,
    );
    let first = response(port).unwrap();
    let first_pid = first
        .split("\r\n\r\n")
        .nth(1)
        .unwrap()
        .split(':')
        .next()
        .unwrap()
        .to_owned();
    let output = logs
        .lock()
        .unwrap()
        .iter()
        .filter_map(|line| line.strip_prefix("@orc-preview "))
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|v| v["type"] == "session")
        .unwrap()["output"]
        .as_str()
        .unwrap()
        .to_owned();
    fs::write(source.join("index.html"), "<h1>changed</h1>").unwrap();
    wait(
        || response(port).is_some_and(|r| r.contains("<h1>changed</h1>")),
        &logs,
    );
    fixture
        .input
        .as_mut()
        .unwrap()
        .write_all(b"{\"action\":\"refresh\",\"site\":\"sample\"}\n")
        .unwrap();
    wait(
        || {
            response(port).is_some_and(|r| {
                r.contains("<h1>changed</h1>") && !r.contains(&format!("{first_pid}:"))
            })
        },
        &logs,
    );
    fixture
        .input
        .as_mut()
        .unwrap()
        .write_all(b"{\"action\":\"stop_site\",\"site\":\"sample\"}\n")
        .unwrap();
    wait(|| TcpStream::connect(("127.0.0.1", port)).is_err(), &logs);
    fixture
        .input
        .as_mut()
        .unwrap()
        .write_all(b"{\"action\":\"start\",\"site\":\"sample\"}\n")
        .unwrap();
    wait(
        || response(port).is_some_and(|r| r.contains("<h1>changed</h1>")),
        &logs,
    );
    fixture.input.take(); // Closing the GUI's control pipe must stop the coordinator.
    wait(
        || {
            fixture
                .child
                .as_mut()
                .unwrap()
                .try_wait()
                .unwrap()
                .is_some()
        },
        &logs,
    );
    wait(|| TcpListener::bind(("127.0.0.1", port)).is_ok(), &logs);
    assert!(
        !PathBuf::from(output).exists(),
        "disposable mirror survived graceful shutdown"
    );
    assert_eq!(
        fs::read_to_string(source.join("index.html")).unwrap(),
        "<h1>changed</h1>"
    );
    println!(
        "PASS: real renderer, live save, refresh changes process, stop/start, disconnected GUI cleanup"
    );
}

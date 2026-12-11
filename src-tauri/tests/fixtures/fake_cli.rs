use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

#[cfg(unix)]
extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
}

fn log_argv() {
    if let Ok(path) = env::var("NETGAUGE_FAKE_CLI_ARGV_LOG") {
        let args: Vec<String> = env::args().skip(1).collect();
        let line = format!("{}\n", args.join("\t"));
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

fn ignore_sigterm() {
    #[cfg(unix)]
    unsafe {
        // SIGTERM = 15, SIG_IGN = 1 on Linux and macOS
        signal(15, 1);
    }
}

fn write_pid_file(path: &str, pid: u32) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{pid}");
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.get(1).map(String::as_str) == Some("--descendant-sleep") {
        ignore_sigterm();
        if let Some(pid_file) = args.get(2) {
            write_pid_file(pid_file, std::process::id());
        }
        // Keep inherited stdout/stderr open while sleeping
        loop {
            thread::sleep(Duration::from_secs(60));
        }
    }

    log_argv();

    let scenario = env::var("NETGAUGE_FAKE_CLI_SCENARIO").unwrap_or_else(|_| "version_ok".into());
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();

    match scenario.as_str() {
        "version_ok" => {
            writeln!(stdout, "Speedtest by Ookla 1.2.0.84 (ea6b677)").unwrap();
        }
        "probe_swap_wait" => {
            if let Ok(entered) = env::var("NETGAUGE_FAKE_CLI_ENTERED_FILE") {
                let _ = fs::write(entered, b"1");
            }
            if let Ok(release) = env::var("NETGAUGE_FAKE_CLI_RELEASE_FILE") {
                for _ in 0..200 {
                    if std::path::Path::new(&release).exists() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
            }
            writeln!(stdout, "Speedtest by Ookla 1.2.0.84 (ea6b677)").unwrap();
        }
        "version_positive_nonzero" => {
            writeln!(stdout, "Speedtest by Ookla 1.2.0.84 (ea6b677)").unwrap();
            std::process::exit(1);
        }
        "version_wrong_sig" => {
            writeln!(stdout, "Other Speed Tool 2.0.0").unwrap();
        }
        "version_old" => {
            writeln!(stdout, "Speedtest by Ookla 1.0.0.1").unwrap();
        }
        "nearby_ok" => {
            writeln!(
                stdout,
                "{{\"servers\":[{{\"id\":1001,\"name\":\"Alpha\",\"location\":\"Rome\",\"country\":\"Italy\"}},{{\"id\":2002,\"name\":\"Beta\",\"location\":\"Milan\",\"country\":\"Italy\"}}]}}"
            )
            .unwrap();
        }
        "normal_split_crlf" => {
            writeln!(stderr, "Ookla collects certain data through Speedtest that may be considered personally identifiable.").unwrap();
            writeln!(stderr, "License acceptance recorded. Continuing.").unwrap();
            let payload = concat!(
                "{\"type\":\"testStart\",\"server\":{\"id\":12345,\"name\":\"Rete Ésempio\",\"location\":\"Roma\",\"country\":\"Italia\"},\"isp\":\"Laboratorio\"}\r\n",
                "{\"type\":\"ping\",\"ping\":{\"latency\":9.25,\"jitter\":0}}\n",
                "{\"type\":\"download\",\"download\":{\"bandwidth\":38404104,\"progress\":1.2,\"latency\":{\"iqm\":31.5}}}\r\n",
                "{\"type\":\"upload\",\"upload\":{\"bandwidth\":12500000,\"progress\":-0.1,\"latency\":42}}\n",
                "{\"type\":\"result\",\"timestamp\":\"2026-01-02T03:04:05+01:00\",\"ping\":{\"latency\":9.25,\"jitter\":0},\"download\":{\"bandwidth\":120000000,\"latency\":{\"iqm\":32}},\"upload\":{\"bandwidth\":12500000},\"packetLoss\":null,\"server\":{\"id\":\"12345\",\"name\":\"Rete Ésempio\",\"location\":\"Roma\",\"country\":\"Italia\"},\"isp\":\"Laboratorio\",\"result\":{\"url\":\"https://www.speedtest.net/result/1234567890\"},\"interface\":{\"internalIp\":\"192.0.2.1\"}}"
            );
            // Write in 7-byte chunks to split UTF-8 multibyte character 'É' across reads
            for chunk in payload.as_bytes().chunks(7) {
                stdout.write_all(chunk).unwrap();
                stdout.flush().unwrap();
                thread::sleep(Duration::from_millis(2));
            }
        }
        "flood_no_ack" => {
            writeln!(
                stdout,
                "{{\"type\":\"testStart\",\"server\":{{\"id\":12345,\"name\":\"Flood\",\"location\":\"Roma\",\"country\":\"Italia\"}},\"isp\":\"Lab\"}}"
            )
            .unwrap();
            // Emit 80 KiB overlong line
            let overlong = format!("{{\"type\":\"unknown\",\"pad\":\"{}\"}}", "x".repeat(80 * 1024));
            writeln!(stdout, "{overlong}").unwrap();
            // Flood > 100 samples + stderr noise
            for i in 0..80 {
                let bw = 10_000_000 + i * 500_000;
                writeln!(
                    stdout,
                    "{{\"type\":\"download\",\"download\":{{\"bandwidth\":{bw},\"progress\":0.5}}}}"
                )
                .unwrap();
                writeln!(stderr, "benign log noise line {i}").unwrap();
            }
            writeln!(
                stdout,
                "{{\"type\":\"result\",\"timestamp\":\"2026-01-02T02:04:05Z\",\"ping\":{{\"latency\":10,\"jitter\":1}},\"download\":{{\"bandwidth\":125000000}},\"upload\":{{\"bandwidth\":25000000}},\"server\":{{\"id\":12345,\"name\":\"Flood\",\"location\":\"Roma\",\"country\":\"Italia\"}},\"isp\":\"Lab\"}}"
            )
            .unwrap();
        }
        "result_then_nonzero" => {
            writeln!(
                stdout,
                "{{\"type\":\"result\",\"timestamp\":\"2026-01-02T02:04:05Z\",\"ping\":{{\"latency\":10}},\"download\":{{\"bandwidth\":12500000}},\"upload\":{{\"bandwidth\":12500000}},\"server\":{{\"id\":12345}}}}"
            )
            .unwrap();
            stdout.flush().unwrap();
            std::process::exit(1);
        }
        "result_then_error_log" => {
            writeln!(
                stdout,
                "{{\"type\":\"result\",\"timestamp\":\"2026-01-02T02:04:05Z\",\"ping\":{{\"latency\":10}},\"download\":{{\"bandwidth\":12500000}},\"upload\":{{\"bandwidth\":12500000}},\"server\":{{\"id\":12345}}}}"
            )
            .unwrap();
            writeln!(
                stdout,
                "{{\"type\":\"log\",\"level\":\"error\",\"message\":\"Too many requests\"}}"
            )
            .unwrap();
        }
        "two_finals" => {
            let line = "{\"type\":\"result\",\"timestamp\":\"2026-01-02T02:04:05Z\",\"ping\":{\"latency\":10},\"download\":{\"bandwidth\":12500000},\"upload\":{\"bandwidth\":12500000},\"server\":{\"id\":12345}}";
            writeln!(stdout, "{line}").unwrap();
            writeln!(stdout, "{line}").unwrap();
        }
        "no_result_exit_zero" => {
            writeln!(stdout, "{{\"type\":\"ping\",\"ping\":{{\"latency\":8.0}}}}").unwrap();
        }
        "error_then_privacy" => {
            writeln!(
                stdout,
                "{{\"type\":\"error\",\"message\":\"Cannot open socket to server\"}}"
            )
            .unwrap();
            writeln!(
                stderr,
                "Ookla collects certain data. Please see our Privacy Policy at speedtest.net/privacy"
            )
            .unwrap();
            std::process::exit(1);
        }
        "server_mismatch" => {
            writeln!(
                stdout,
                "{{\"type\":\"result\",\"timestamp\":\"2026-01-02T02:04:05Z\",\"ping\":{{\"latency\":10}},\"download\":{{\"bandwidth\":12500000}},\"upload\":{{\"bandwidth\":12500000}},\"server\":{{\"id\":99999}}}}"
            )
            .unwrap();
        }
        "descendant_ignore_sigterm" => {
            ignore_sigterm();
            let pid_file = env::var("NETGAUGE_FAKE_CLI_PID_FILE").expect("pid file required");
            let _ = fs::remove_file(&pid_file);
            write_pid_file(&pid_file, std::process::id());

            let exe = env::current_exe().unwrap();
            let _child = Command::new(exe)
                .arg("--descendant-sleep")
                .arg(&pid_file)
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("spawn descendant");

            writeln!(
                stdout,
                "{{\"type\":\"testStart\",\"server\":{{\"id\":12345}},\"isp\":\"Test\"}}"
            )
            .unwrap();
            writeln!(stdout, "{{\"type\":\"ping\",\"ping\":{{\"latency\":11.0}}}}").unwrap();
            stdout.flush().unwrap();

            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
        "root_exit_leaked_pipe" => {
            let pid_file = env::var("NETGAUGE_FAKE_CLI_PID_FILE").expect("pid file required");
            let _ = fs::remove_file(&pid_file);
            write_pid_file(&pid_file, std::process::id());

            let exe = env::current_exe().unwrap();
            let _child = Command::new(exe)
                .arg("--descendant-sleep")
                .arg(&pid_file)
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("spawn descendant");

            writeln!(
                stdout,
                "{{\"type\":\"result\",\"timestamp\":\"2026-01-02T02:04:05Z\",\"ping\":{{\"latency\":10}},\"download\":{{\"bandwidth\":12500000}},\"upload\":{{\"bandwidth\":12500000}},\"server\":{{\"id\":12345}}}}"
            )
            .unwrap();
            stdout.flush().unwrap();
            // Exit root immediately while descendant keeps stdout/stderr open
            std::process::exit(0);
        }
        "probe_leak" => {
            let pid_file = env::var("NETGAUGE_FAKE_CLI_PID_FILE").expect("pid file required");
            let _ = fs::remove_file(&pid_file);
            write_pid_file(&pid_file, std::process::id());

            let exe = env::current_exe().unwrap();
            let _child = Command::new(exe)
                .arg("--descendant-sleep")
                .arg(&pid_file)
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("spawn descendant");

            writeln!(stdout, "Speedtest by Ookla 1.2.0.84 (ea6b677)").unwrap();
            stdout.flush().unwrap();
            std::process::exit(0);
        }
        "nearby_leak" => {
            let pid_file = env::var("NETGAUGE_FAKE_CLI_PID_FILE").expect("pid file required");
            let _ = fs::remove_file(&pid_file);
            write_pid_file(&pid_file, std::process::id());

            let exe = env::current_exe().unwrap();
            let _child = Command::new(exe)
                .arg("--descendant-sleep")
                .arg(&pid_file)
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("spawn descendant");

            writeln!(
                stdout,
                "{{\"servers\":[{{\"id\":1001,\"name\":\"Alpha\",\"location\":\"Rome\",\"country\":\"Italy\"}}]}}"
            )
            .unwrap();
            stdout.flush().unwrap();
            std::process::exit(0);
        }
        "silent_hang" => {
            thread::sleep(Duration::from_secs(60));
        }
        other => {
            eprintln!("Unknown fake_cli scenario: {other}");
            std::process::exit(2);
        }
    }
}

// SPDX-License-Identifier: MIT
//! Gherkin contract of the non-blocking stdout log sink, through the public API.
//!
//! The service under test is this test binary re-run on [`service_process`]: a
//! real process whose stdout is a real pipe, left unread until a step reads it.
//! The dropped-lines counter is read from what a real OpenTelemetry Collector
//! received (`docker compose up -d`).

#![cfg(feature = "integration-tests")]

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gherkin::{Feature, GherkinEnv, Scenario, StepType};
use otel_bootstrap::{LogFormat, Telemetry, TelemetryHandles, TraceSampler};
use regex::{Captures, Regex};
use serde_json::Value;

const SERVICE_ENV: &str = "OTEL_BOOTSTRAP_BDD_SERVICE";
const TIMEOUT_ENV: &str = "OTEL_BOOTSTRAP_BDD_SHUTDOWN_TIMEOUT_MS";
const COLLECTOR: &str = "http://127.0.0.1:4317";
const COLLECTED_METRICS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/collector-output/metrics.jsonl"
);
/// A service that has not answered by now is blocked, which is the failure
/// under test.
const DEADLINE: Duration = Duration::from_secs(60);
/// How long an exit is watched to see that it is waiting for the reader.
const STILL_WAITING: Duration = Duration::from_millis(500);
const REPLY: &str = "probe:";

// ── the service under test ──────────────────────────────────────────────────

fn reply(text: &str) {
    let _ = writeln!(std::io::stderr(), "{REPLY}{text}");
}

fn log_lines(class: &str, count: u64) {
    let padding = "p".repeat(160);
    for seq in 0..count {
        match class {
            "ordinary" => tracing::info!(seq, padding, "ordinary"),
            "warning" => tracing::warn!(seq, padding, "warning"),
            "audit" => tracing::info!(target: "bdd.audit", seq, padding, "audit"),
            other => panic!("unknown class {other}"),
        }
    }
}

/// Runs the commands the steps send on stdin; does nothing in a normal test run.
#[test]
fn service_process() {
    let Ok(service) = std::env::var(SERVICE_ENV) else {
        return;
    };
    let timeout = Duration::from_millis(std::env::var(TIMEOUT_ENV).unwrap().parse().unwrap());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _entered = runtime.enter();
    let mut handles: Option<TelemetryHandles> = Some(
        Telemetry::builder(&service)
            .with_default_endpoint(COLLECTOR)
            .with_log_format(LogFormat::Json)
            .with_log_filter("info")
            .with_logs(false)
            // No spans: the collector's trace file belongs to the trace tests.
            .with_sampler(TraceSampler::AlwaysOff)
            .with_metrics(true)
            // Only shutdown exports, so the collector sees the final counts.
            .with_metric_export_interval(Duration::from_secs(3600))
            .with_shutdown_timeout(timeout)
            .init()
            .unwrap(),
    );
    reply("ready");
    for command in std::io::stdin().lines() {
        let command = command.unwrap();
        match command.split(' ').collect::<Vec<_>>().as_slice() {
            ["log", class, count] => log_lines(class, count.parse().unwrap()),
            ["shutdown"] => handles.as_ref().unwrap().shutdown().unwrap(),
            ["drop"] => drop(handles.take()),
            // No destructors run: only the flushes above stand between the
            // queue and the exit.
            ["exit"] => std::process::exit(0),
            other => panic!("unknown command {other:?}"),
        }
        reply(&command);
    }
}

// ── the steps' view of it ───────────────────────────────────────────────────

/// Forward the lines of `source` to a channel; it disconnects at end of file.
fn lines_of(source: impl Read + Send + 'static) -> Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(source).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

#[derive(Debug)]
struct Service {
    name: String,
    child: Child,
    stdin: ChildStdin,
    stderr: Receiver<String>,
    seen: Vec<String>,
    stdout: Option<Receiver<String>>,
    /// Length of the collector's metrics file before this service started.
    metrics_from: u64,
}

impl Service {
    fn start(shutdown_timeout: Duration) -> Self {
        static STARTED: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "stdout-bdd-{}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            STARTED.fetch_add(1, Ordering::Relaxed)
        );
        let metrics_from = std::fs::metadata(COLLECTED_METRICS).map_or(0, |m| m.len());
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "service_process",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(SERVICE_ENV, &name)
            .env(TIMEOUT_ENV, shutdown_timeout.as_millis().to_string())
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", COLLECTOR)
            .env_remove("RUST_LOG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut service = Self {
            name,
            stdin: child.stdin.take().unwrap(),
            stderr: lines_of(child.stderr.take().unwrap()),
            child,
            seen: Vec::new(),
            stdout: None,
            metrics_from,
        };
        service.await_reply("ready");
        service
    }

    fn send(&mut self, command: &str) {
        writeln!(self.stdin, "{command}").unwrap();
    }

    /// Whether the service answers `command` within `patience`.
    fn answers(&mut self, command: &str, patience: Duration) -> bool {
        let expected = format!("{REPLY}{command}");
        let deadline = Instant::now() + patience;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.stderr.recv_timeout(left) {
                Ok(line) => {
                    let found = line.ends_with(&expected);
                    self.seen.push(line);
                    if found {
                        return true;
                    }
                }
                Err(RecvTimeoutError::Timeout) => return false,
                Err(RecvTimeoutError::Disconnected) => {
                    panic!(
                        "service exited before {command:?}; stderr: {:#?}",
                        self.seen
                    )
                }
            }
        }
    }

    fn await_reply(&mut self, command: &str) {
        assert!(
            self.answers(command, DEADLINE),
            "no answer to {command:?}; stderr: {:#?}",
            self.seen
        );
    }

    fn run(&mut self, command: &str) {
        self.send(command);
        self.await_reply(command);
    }

    /// Start draining stdout, which until now nobody has read.
    fn resume_reader(&mut self) {
        let mut pipe = self.child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut out = String::new();
            pipe.read_to_string(&mut out).unwrap();
            let _ = tx.send(out);
        });
        self.stdout = Some(rx);
    }

    /// Exit the process and return everything its stdout carried.
    fn exit(&mut self) -> String {
        if self.stdout.is_none() {
            self.resume_reader();
        }
        self.send("exit");
        let out = self
            .stdout
            .take()
            .unwrap()
            .recv_timeout(DEADLINE)
            .expect("the service closes its stdout when it exits");
        // Stderr closes with the process.
        loop {
            match self.stderr.recv_timeout(DEADLINE) {
                Ok(line) => self.seen.push(line),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    panic!("service did not exit; stderr: {:#?}", self.seen)
                }
            }
        }
        let status = self.child.wait().unwrap();
        assert!(status.success(), "{status}; stderr: {:#?}", self.seen);
        out
    }

    fn reported_unwritten_lines(&self) -> Option<&String> {
        self.seen
            .iter()
            .find(|line| line.contains("were not written within"))
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// JSON events on `out`. The test harness's header shares stdout and may prefix
/// the first event on the same line.
fn events(out: &str) -> Vec<Value> {
    out.lines()
        .filter_map(|l| serde_json::from_str(&l[l.find('{')?..]).ok())
        .collect()
}

fn sequence_of(out: &str, message: &str) -> Vec<u64> {
    events(out)
        .iter()
        .filter(|e| e["fields"]["message"] == message)
        .map(|e| e["fields"]["seq"].as_u64().unwrap())
        .collect()
}

fn attribute<'v>(holder: &'v Value, key: &str) -> Option<&'v str> {
    holder["attributes"]
        .as_array()?
        .iter()
        .find(|kv| kv["key"] == key)?["value"]["stringValue"]
        .as_str()
}

/// `log.stdout.dropped` of `class` in one line of the collector's metrics file,
/// if that line is the export of `service`.
fn dropped_in(export: &Value, service: &str, class: &str) -> Option<u64> {
    let resource = export["resourceMetrics"]
        .as_array()?
        .iter()
        .find(|r| attribute(&r["resource"], "service.name") == Some(service))?;
    let point = resource["scopeMetrics"]
        .as_array()?
        .iter()
        .filter_map(|scope| scope["metrics"].as_array())
        .flatten()
        .find(|metric| metric["name"] == "log.stdout.dropped")?["sum"]["dataPoints"]
        .as_array()?
        .iter()
        .find(|point| attribute(point, "log.stdout.class") == Some(class))?;
    // OTLP JSON writes 64-bit integers as strings, and omits a zero.
    match &point["asInt"] {
        Value::String(text) => text.parse().ok(),
        number => Some(number.as_u64().unwrap_or(0)),
    }
}

/// Follow the collector's metrics file until it holds the export of `service`.
fn dropped_at_collector(service: &str, metrics_from: u64, class: &str) -> u64 {
    let mut tail = Command::new("tail")
        .args([
            "-c",
            &format!("+{}", metrics_from + 1),
            "-F",
            COLLECTED_METRICS,
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = lines_of(tail.stdout.take().unwrap());
    let deadline = Instant::now() + DEADLINE;
    let dropped = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(line) = lines.recv_timeout(left) else {
            break None;
        };
        let found = serde_json::from_str(&line)
            .ok()
            .and_then(|export| dropped_in(&export, service, class));
        if found.is_some() {
            break found;
        }
    };
    let _ = tail.kill();
    let _ = tail.wait();
    dropped.unwrap_or_else(|| {
        panic!("the collector never received log.stdout.dropped{{{class}}} from {service}")
    })
}

// ── steps ───────────────────────────────────────────────────────────────────

#[derive(Debug, Default)]
struct StdoutWorld {
    service: Option<Service>,
    /// Lines logged, by message: `ordinary`, `warning`, `audit`.
    logged: [u64; 3],
    out: String,
    exit_waited: bool,
}

const CLASSES: [(&str, &str); 3] = [
    ("ordinary", "other"),
    ("warning", "warn_or_error"),
    ("audit", "audit"),
];

impl StdoutWorld {
    fn service(&mut self) -> &mut Service {
        self.service.as_mut().expect("a Given starts the service")
    }

    fn log(&mut self, class: usize, count: u64) {
        let message = CLASSES[class].0;
        self.service().run(&format!("log {message} {count}"));
        self.logged[class] += count;
    }
}

fn command_for(exit: &str) -> &'static str {
    match exit {
        "shuts down" => "shutdown",
        "drops its telemetry" => "drop",
        other => panic!("unknown exit {other}"),
    }
}

fn stalled_service(world: &mut StdoutWorld) {
    world.service = Some(Service::start(DEADLINE));
}

fn overflowed_service(world: &mut StdoutWorld, ordinary: u64, warnings: u64, audit: u64) {
    world.service = Some(Service::start(DEADLINE));
    for (class, count) in [ordinary, warnings, audit].into_iter().enumerate() {
        world.log(class, count);
    }
}

fn queued_service(world: &mut StdoutWorld, count: u64) {
    world.service = Some(Service::start(DEADLINE));
    world.log(0, count);
}

fn queued_service_with_timeout(world: &mut StdoutWorld, timeout_ms: u64, count: u64) {
    world.service = Some(Service::start(Duration::from_millis(timeout_ms)));
    world.log(0, count);
}

fn logs_ordinary_lines(world: &mut StdoutWorld, count: u64) {
    world.log(0, count);
}

fn exits_as_reader_resumes(world: &mut StdoutWorld, exit: &str) {
    let command = command_for(exit);
    let service = world.service();
    service.send(command);
    let answered_while_stalled = service.answers(command, STILL_WAITING);
    service.resume_reader();
    if !answered_while_stalled {
        service.await_reply(command);
    }
    world.out = service.exit();
    world.exit_waited = !answered_while_stalled;
}

fn exits_while_stalled(world: &mut StdoutWorld, exit: &str) {
    world.service().run(command_for(exit));
}

fn log_calls_returned(world: &mut StdoutWorld) {
    let command = format!("{REPLY}log ordinary {}", world.logged[0]);
    let service = world.service();
    assert!(service.seen.iter().any(|line| line.ends_with(&command)));
    assert!(service.stdout.is_none(), "nothing has read the pipe");
}

fn lines_in_order_and_drops_reported(world: &mut StdoutWorld) {
    let logged = world.logged[0];
    let out = &world.out;
    let seqs = sequence_of(out, "ordinary");
    assert!(!seqs.is_empty() && (seqs.len() as u64) < logged);
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "order must be kept");
    let noticed: u64 = events(out)
        .iter()
        .filter_map(|e| e["fields"]["dropped_lines"].as_u64())
        .sum();
    assert!(
        noticed >= logged - seqs.len() as u64,
        "the warnings report {noticed} dropped lines, {} are missing",
        logged - seqs.len() as u64
    );
}

fn collector_counted(world: &mut StdoutWorld, amount: &str, class: &str) {
    let service = world.service();
    let dropped = dropped_at_collector(&service.name, service.metrics_from, class);
    assert_eq!(dropped > 0, amount == "above zero", "{class}: {dropped}");
}

fn every_line_accounted_for(world: &mut StdoutWorld) {
    let name = world.service().name.clone();
    let metrics_from = world.service().metrics_from;
    for (index, (message, class)) in CLASSES.into_iter().enumerate() {
        let written = sequence_of(&world.out, message).len() as u64;
        let dropped = dropped_at_collector(&name, metrics_from, class);
        // The SDK's own lines may add to a class's drops, never subtract.
        assert!(
            written + dropped >= world.logged[index] && written <= world.logged[index],
            "{class}: {written} written, {dropped} dropped, {} logged",
            world.logged[index]
        );
    }
}

fn exit_waited(world: &mut StdoutWorld) {
    assert!(
        world.exit_waited,
        "the exit returned while lines were still queued"
    );
}

fn all_lines_written(world: &mut StdoutWorld, count: u64) {
    assert_eq!(
        sequence_of(&world.out, "ordinary"),
        (0..count).collect::<Vec<_>>()
    );
    assert_eq!(world.service().reported_unwritten_lines(), None);
}

fn unwritten_lines_reported(world: &mut StdoutWorld) {
    let service = world.service();
    let report = service
        .reported_unwritten_lines()
        .unwrap_or_else(|| panic!("no report; stderr: {:#?}", service.seen));
    assert!(!report.contains(" 0 queued log lines"), "{report}");
}

// ── the runner ──────────────────────────────────────────────────────────────

type StepFn = fn(&mut StdoutWorld, &Captures<'_>);

fn number(captures: &Captures<'_>, group: usize) -> u64 {
    captures[group].parse().unwrap()
}

/// Each step definition and the step text it binds to.
const STEPS: &[(StepType, &str, StepFn)] = &[
    (
        StepType::Given,
        r"^a service logging to a stdout nobody is reading$",
        |w, _| stalled_service(w),
    ),
    (
        StepType::Given,
        r"^a service whose stalled stdout overflowed with (\d+) ordinary, (\d+) WARN and (\d+) audit lines$",
        |w, c| overflowed_service(w, number(c, 1), number(c, 2), number(c, 3)),
    ),
    (
        StepType::Given,
        r"^a service with (\d+) lines queued behind a stdout nobody is reading$",
        |w, c| queued_service(w, number(c, 1)),
    ),
    (
        StepType::Given,
        r"^a service with a (\d+) ms shutdown timeout and (\d+) lines queued behind a stdout nobody is reading$",
        |w, c| queued_service_with_timeout(w, number(c, 1), number(c, 2)),
    ),
    (StepType::When, r"^it logs (\d+) ordinary lines$", |w, c| {
        logs_ordinary_lines(w, number(c, 1));
    }),
    (
        StepType::When,
        r"^the service (shuts down|drops its telemetry) and its reader resumes$",
        |w, c| exits_as_reader_resumes(w, &c[1]),
    ),
    (
        StepType::When,
        r"^the service (shuts down|drops its telemetry) while its reader stays stalled$",
        |w, c| exits_while_stalled(w, &c[1]),
    ),
    (
        StepType::Then,
        r"^every log call has returned with stdout still unread$",
        |w, _| log_calls_returned(w),
    ),
    (
        StepType::Then,
        r"^stdout carries the ordinary lines in order and says lines were dropped$",
        |w, _| lines_in_order_and_drops_reported(w),
    ),
    (
        StepType::Then,
        r#"^log\.stdout\.dropped at the collector is (zero|above zero) for "(\w+)"$"#,
        |w, c| collector_counted(w, &c[1], &c[2]),
    ),
    (
        StepType::Then,
        r"^the lines of each class on stdout or counted dropped cover every line logged$",
        |w, _| every_line_accounted_for(w),
    ),
    (
        StepType::Then,
        r"^the exit waited for the reader$",
        |w, _| {
            exit_waited(w);
        },
    ),
    (
        StepType::Then,
        r"^all (\d+) lines are on stdout$",
        |w, c| {
            all_lines_written(w, number(c, 1));
        },
    ),
    (
        StepType::Then,
        r"^stderr says how many lines were not written$",
        |w, _| unwritten_lines_reported(w),
    ),
];

/// The step texts of every run of `scenario`: one, or one per examples row of
/// an outline with its placeholders filled in.
fn runs_of(scenario: &Scenario) -> Vec<Vec<(StepType, String)>> {
    let steps: Vec<_> = scenario
        .steps
        .iter()
        .map(|step| (step.ty, step.value.clone()))
        .collect();
    if scenario.examples.is_empty() {
        return vec![steps];
    }
    let mut runs = Vec::new();
    for examples in &scenario.examples {
        let rows = &examples.table.as_ref().expect("examples have a table").rows;
        let (header, rows) = rows.split_first().expect("examples have a header");
        for row in rows {
            let filled = steps.iter().map(|(ty, text)| {
                let text = header
                    .iter()
                    .zip(row)
                    .fold(text.clone(), |text, (name, value)| {
                        text.replace(&format!("<{name}>"), value)
                    });
                (*ty, text)
            });
            runs.push(filled.collect());
        }
    }
    runs
}

/// Run one step; a step no definition binds to fails the scenario.
fn run_step(world: &mut StdoutWorld, ty: StepType, text: &str) {
    let (step, captures) = STEPS
        .iter()
        .filter(|(bound, ..)| *bound == ty)
        .find_map(|(_, pattern, step)| Some((step, Regex::new(pattern).unwrap().captures(text)?)))
        .unwrap_or_else(|| panic!("no step definition for {ty:?} {text:?}"));
    step(world, &captures);
}

/// Runs the feature's scenarios one after the other, each in a fresh world.
#[test]
fn nonblocking_stdout_log() {
    let feature = Feature::parse_path(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/features/nonblocking_stdout_log.feature"
        ),
        GherkinEnv::default(),
    )
    .unwrap();
    assert!(!feature.scenarios.is_empty(), "the feature has no scenario");
    assert!(
        feature.rules.is_empty() && feature.background.is_none(),
        "rules and backgrounds are not run"
    );
    for scenario in &feature.scenarios {
        let runs = runs_of(scenario);
        assert!(!runs.is_empty(), "no examples: {}", scenario.name);
        for steps in runs {
            let mut world = StdoutWorld::default();
            for (ty, text) in steps {
                // Shown by the harness when the test fails.
                println!("{}: {ty:?} {text}", scenario.name);
                run_step(&mut world, ty, &text);
            }
        }
    }
}

// SPDX-License-Identifier: MIT
use super::*;
use std::io::{BufRead, BufReader, Read};
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::sync::{Condvar, Mutex};

use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};
use tracing_subscriber::layer::SubscriberExt;

// ── fixtures ────────────────────────────────────────────────────────────────

/// A reader that has stopped draining: writes block until opened. This is
/// what a full pipe looks like to the writing thread.
#[derive(Clone, Default)]
struct Gate(Arc<(Mutex<bool>, Condvar)>);

impl Gate {
    fn open(&self) {
        *self.0.0.lock().unwrap() = true;
        self.0.1.notify_all();
    }

    fn wait(&self) {
        let mut open = self.0.0.lock().unwrap();
        while !*open {
            open = self.0.1.wait(open).unwrap();
        }
    }
}

#[derive(Clone, Default)]
struct GatedSink {
    gate: Gate,
    out: Arc<Mutex<Vec<u8>>>,
}

impl GatedSink {
    fn text(&self) -> String {
        String::from_utf8(self.out.lock().unwrap().clone()).unwrap()
    }
}

impl Write for GatedSink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.gate.wait();
        self.out.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct FailingSink;

impl Write for FailingSink {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn uniform(bytes: usize) -> Budgets {
    Budgets {
        other: bytes,
        warn_or_error: bytes,
        audit: bytes,
    }
}

fn no_notice(_: DropCounts) {}

/// In-memory metric export the test reads back after a forced flush.
#[derive(Clone, Default)]
struct MetricsProbe(InMemoryMetricExporter);

impl MetricsProbe {
    fn reader(&self) -> PeriodicReader<InMemoryMetricExporter> {
        PeriodicReader::builder(self.0.clone()).build()
    }

    /// `log.stdout.dropped` by `log.stdout.class` as of now; panics if the
    /// counter is not registered on `provider`.
    fn dropped_by_class(&self, provider: &SdkMeterProvider) -> DropCounts {
        self.0.reset();
        // The OTLP reader, aimed at a dead endpoint in the child, fails its
        // flush; the in-memory export this reads is unaffected.
        let _ = provider.force_flush();
        let exported = self.0.get_finished_metrics().unwrap();
        let metric = exported
            .iter()
            .flat_map(|rm| rm.scope_metrics())
            .flat_map(|s| s.metrics())
            .find(|m| m.name() == "log.stdout.dropped")
            .expect("log.stdout.dropped is registered");
        let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
            panic!("log.stdout.dropped must be a u64 counter");
        };
        let mut d = DropCounts::default();
        for p in sum.data_points() {
            let class = p
                .attributes()
                .find(|kv| kv.key.as_str() == "log.stdout.class")
                .map(|kv| kv.value.as_str().into_owned())
                .expect("every series carries log.stdout.class");
            match class.as_str() {
                "other" => d.other = p.value(),
                "warn_or_error" => d.warn_or_error = p.value(),
                "audit" => d.audit = p.value(),
                other => panic!("unexpected class {other}"),
            }
        }
        d
    }
}

/// Emit `n` JSON events through a `fmt` layer on its own thread, the way a
/// service's worker logs, and report whether it finished within `deadline`.
fn emit<M>(make_writer: M, n: u64, deadline: Duration) -> (bool, std::thread::JoinHandle<()>)
where
    M: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    let (done_tx, done_rx) = mpsc::channel();
    let emitter = std::thread::spawn(move || {
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_writer(make_writer),
        );
        tracing::subscriber::with_default(subscriber, || {
            for seq in 0..n {
                tracing::info!(seq, "request served");
            }
        });
        let _ = done_tx.send(());
    });
    (done_rx.recv_timeout(deadline).is_ok(), emitter)
}

/// Lines of `text` that hold a JSON event. The child's libtest header shares
/// stdout and may prefix the first event on the same line.
fn json_events(text: &str) -> Vec<serde_json::Value> {
    text.lines()
        .filter_map(|l| serde_json::from_str(&l[l.find('{')?..]).ok())
        .collect()
}

// ── in-process: the queue itself ────────────────────────────────────────────

/// The harness itself: a sink written directly on the logging thread blocks
/// that thread for as long as the reader is stalled. Without this the test
/// below could pass against a gate that never blocked anything.
#[test]
fn direct_writer_blocks_logging_thread_while_reader_stalled() {
    let sink = GatedSink::default();
    let direct = {
        let sink = sink.clone();
        move || sink.clone()
    };
    let (finished, emitter) = emit(direct, 1, Duration::from_millis(300));
    assert!(
        !finished,
        "a direct write must block while the reader is stalled"
    );
    sink.gate.open();
    emitter.join().unwrap();
    assert!(!sink.out.lock().unwrap().is_empty());
}

static NOTICED: Mutex<DropCounts> = Mutex::new(DropCounts {
    other: 0,
    warn_or_error: 0,
    audit: 0,
});

fn record_notice(d: DropCounts) {
    let mut n = NOTICED.lock().unwrap();
    n.other += d.other;
    n.warn_or_error += d.warn_or_error;
    n.audit += d.audit;
}

#[test]
fn stalled_reader_drops_lines_instead_of_blocking_and_keeps_order() {
    const EVENTS: u64 = 5_000;
    let sink = GatedSink::default();
    // A pipe's worth of buffer, so a stalled reader overflows it quickly.
    let (writer, worker) =
        NonBlockingWriter::spawn(sink.clone(), uniform(64 * 1024), record_notice).unwrap();

    let (finished, emitter) = emit(writer.clone(), EVENTS, Duration::from_secs(5));
    assert!(
        finished,
        "logging threads must not wait on a stalled reader"
    );
    emitter.join().unwrap();
    let dropped = writer.dropped();
    assert!(
        dropped.other > 0,
        "a stalled reader must overflow the bounded queue"
    );

    sink.gate.open();
    assert!(
        writer.flush(Duration::from_secs(5)),
        "queue must drain once the reader resumes"
    );

    let seqs: Vec<u64> = json_events(&sink.text())
        .iter()
        .map(|v| v["fields"]["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(
        seqs.len() as u64 + dropped.total(),
        EVENTS,
        "every event is written or counted dropped"
    );
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "lines must leave in the order they were logged"
    );
    assert_eq!(
        *NOTICED.lock().unwrap(),
        dropped,
        "drops are reported, by class, once draining resumes"
    );
    assert_eq!(writer.queued(), (0, 0), "a drained queue holds nothing");

    drop(writer);
    worker.join().unwrap();
}

type NoticeTarget = Mutex<Option<NonBlockingWriter>>;

/// Where the notice test's writer thread logs its notice: the same writer.
static NOTICE_TARGET: NoticeTarget = Mutex::new(None);
static FLUSH_NOTICE_TARGET: NoticeTarget = Mutex::new(None);

fn log_notice(target: &NoticeTarget, tag: &str, d: DropCounts) {
    let target = target.lock().unwrap().clone();
    if let Some(w) = target {
        // The same path the fmt layer takes: an EventWriter dropped on the
        // writer thread.
        let _ = writeln!(
            w.make_writer(),
            "{tag} dropped={} {}",
            d.total(),
            "n".repeat(200)
        );
    }
}

fn notice_into_queue(d: DropCounts) {
    log_notice(&NOTICE_TARGET, "NOTICE", d);
}

fn flush_notice_into_queue(d: DropCounts) {
    log_notice(&FLUSH_NOTICE_TARGET, "FLUSH-NOTICE", d);
}

/// The notice fires right after the first line is written once the reader
/// resumes, while the queue is still nearly full. It must not be dropped by
/// the budget it reports on.
#[test]
fn drop_notice_reaches_sink_while_queue_still_full() {
    const LINE: usize = 100;
    let sink = GatedSink::default();
    // Exactly ten lines fit; after one is written there is room for 100
    // bytes, less than the notice's 200-odd.
    let (writer, worker) =
        NonBlockingWriter::spawn(sink.clone(), uniform(10 * LINE), notice_into_queue).unwrap();
    *NOTICE_TARGET.lock().unwrap() = Some(writer.clone());

    let mut line = vec![b'x'; LINE - 1];
    line.push(b'\n');
    for _ in 0..11 {
        writer.enqueue(line.clone(), Class::Other);
    }
    assert_eq!(writer.dropped().total(), 1);

    sink.gate.open();
    assert!(writer.flush(Duration::from_secs(5)));

    assert!(
        sink.text().contains("NOTICE dropped=1"),
        "the notice must reach the sink: {:?}",
        sink.text()
    );
    assert_eq!(
        writer.dropped().total(),
        1,
        "the notice itself must not be counted dropped"
    );

    NOTICE_TARGET.lock().unwrap().take();
    drop(writer);
    worker.join().unwrap();
}

/// A flush reports the drops the once-a-second notice has not reached yet, in
/// the sink and before it returns: a process that exits on the flush's return
/// has nothing else to report them.
#[test]
fn flush_reports_drops_the_notice_interval_has_not_released() {
    let sink = GatedSink::default();
    sink.gate.open();
    let (writer, worker) =
        NonBlockingWriter::spawn(sink.clone(), uniform(100), flush_notice_into_queue).unwrap();
    *FLUSH_NOTICE_TARGET.lock().unwrap() = Some(writer.clone());

    // Refused: longer than the whole queue budget.
    writer.enqueue(vec![b'x'; 101], Class::Other);
    assert!(writer.flush(Duration::from_secs(5)));
    assert_eq!(sink.text().matches("FLUSH-NOTICE dropped=1").count(), 1);

    // Inside the interval opened by the first report: no notice is due.
    writer.enqueue(vec![b'x'; 101], Class::Other);
    assert!(writer.flush(Duration::from_secs(5)));
    assert_eq!(
        sink.text().matches("FLUSH-NOTICE dropped=1").count(),
        2,
        "the flush must write the second drop's notice before it returns: {:?}",
        sink.text()
    );

    FLUSH_NOTICE_TARGET.lock().unwrap().take();
    drop(writer);
    worker.join().unwrap();
}

/// Lines refused for lack of room never touch the byte counter, so they
/// cannot eat the reserve another class is admitted against.
#[test]
fn refused_lines_cannot_make_a_reserved_line_fail() {
    const AUDIT_LINES: usize = 2_000;
    const AUDIT_LINE: usize = 10;
    const HAMMERS: usize = 4;
    let sink = GatedSink::default();
    let budgets = Budgets {
        other: 100,
        warn_or_error: 100,
        audit: 100 + AUDIT_LINES * AUDIT_LINE,
    };
    let (writer, worker) = NonBlockingWriter::spawn(sink.clone(), budgets, no_notice).unwrap();
    // Ordinary lines have exactly their budget; every further one is refused.
    writer.enqueue(vec![b'o'; 100], Class::Other);

    let barrier = Arc::new(std::sync::Barrier::new(HAMMERS + 1));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hammers: Vec<_> = (0..HAMMERS)
        .map(|_| {
            let (writer, barrier, stop) = (writer.clone(), barrier.clone(), stop.clone());
            std::thread::spawn(move || {
                barrier.wait();
                let mut refused = 0_u64;
                while !stop.load(Ordering::Acquire) {
                    // Each is far past the audit cap on its own.
                    writer.enqueue(vec![b'r'; 30_000], Class::Other);
                    refused += 1;
                }
                refused
            })
        })
        .collect();

    barrier.wait();
    for _ in 0..AUDIT_LINES {
        writer.enqueue(vec![b'a'; AUDIT_LINE], Class::Audit);
        std::thread::yield_now();
    }
    stop.store(true, Ordering::Release);
    let refused: u64 = hammers.into_iter().map(|h| h.join().unwrap()).sum();

    let dropped = writer.dropped();
    assert_eq!(
        dropped.audit, 0,
        "refused lines must not shrink the reserve"
    );
    assert_eq!(dropped.other, refused, "each refused line is counted once");
    assert_eq!(
        writer.queued(),
        (1 + AUDIT_LINES, 100 + AUDIT_LINES * AUDIT_LINE),
        "only admitted lines are held"
    );

    sink.gate.open();
    drop(writer);
    worker.join().unwrap();
}

fn panicking_notice(_: DropCounts) {
    panic!("a layer panicked while logging the drop notice");
}

#[test]
fn panicking_notice_does_not_stop_the_writer() {
    let sink = GatedSink::default();
    let (writer, worker) =
        NonBlockingWriter::spawn(sink.clone(), uniform(6), panicking_notice).unwrap();
    writer.enqueue(b"first\n".to_vec(), Class::Other);
    writer.enqueue(b"dropped\n".to_vec(), Class::Other);
    sink.gate.open();
    assert!(writer.flush(Duration::from_secs(5)));
    // The notice has run, and panicked, by now: it runs after the line that
    // preceded the flush. The writer must still be alive.
    writer.enqueue(b"after\n".to_vec(), Class::Other);
    assert!(
        writer.flush(Duration::from_secs(5)),
        "the writer thread must survive a panicking notice"
    );
    assert_eq!(sink.text(), "first\nafter\n");
    drop(writer);
    worker.join().unwrap();
}

#[test]
fn flush_gives_up_after_timeout_and_reports_what_is_left() {
    let sink = GatedSink::default();
    let (writer, worker) =
        NonBlockingWriter::spawn(sink.clone(), uniform(1024), no_notice).unwrap();
    writer.enqueue(b"stuck\n".to_vec(), Class::Other);
    assert!(!writer.flush(Duration::from_millis(50)));
    assert_eq!(writer.queued(), (1, 6));
    let report = writer.unflushed_report(Duration::from_millis(50));
    assert!(
        report.contains("1 queued log lines (6 bytes) were not written"),
        "{report}"
    );
    sink.gate.open();
    assert!(writer.flush(Duration::from_secs(5)));
    assert_eq!(sink.text(), "stuck\n");
    drop(writer);
    worker.join().unwrap();
}

/// The mark a timed-out flush returns covers only lines the report also
/// counts: a line queued after the mark is read is not under it, so a later
/// flush still waits for it.
#[test]
fn stall_mark_excludes_lines_queued_after_it_was_read() {
    let sink = GatedSink::default();
    let (writer, worker) =
        NonBlockingWriter::spawn(sink.clone(), uniform(1024), no_notice).unwrap();
    writer.enqueue(b"stuck\n".to_vec(), Class::Other);
    assert!(!writer.flush(Duration::from_millis(50)));
    let (mark, report) = writer.stall(Duration::from_millis(50), || {
        writer.enqueue(b"in the gap\n".to_vec(), Class::Other);
    });
    assert_eq!(mark, 1, "the mark is read before the gap");
    assert_eq!(writer.admitted(), 2);
    assert!(
        report.contains("2 queued log lines (17 bytes) were not written"),
        "the report is read after the gap: {report}"
    );
    sink.gate.open();
    assert!(writer.flush(Duration::from_secs(5)));
    assert_eq!(sink.text(), "stuck\nin the gap\n");
    drop(writer);
    worker.join().unwrap();
}

#[test]
fn line_refused_by_sink_counts_as_dropped_in_its_class() {
    let (writer, worker) = NonBlockingWriter::spawn(FailingSink, uniform(1024), no_notice).unwrap();
    writer.enqueue(b"lost\n".to_vec(), Class::Other);
    writer.enqueue(b"lost\n".to_vec(), Class::Audit);
    writer.enqueue(Vec::new(), Class::Other);
    assert!(writer.flush(Duration::from_secs(5)));
    assert_eq!(
        writer.dropped(),
        DropCounts {
            other: 1,
            warn_or_error: 0,
            audit: 1
        }
    );
    drop(writer);
    worker.join().unwrap();
}

#[test]
fn line_queued_after_the_writer_is_gone_counts_as_dropped() {
    let (tx, rx) = mpsc::channel();
    drop(rx);
    let writer = NonBlockingWriter {
        tx,
        counters: Arc::default(),
        budgets: uniform(1024),
    };
    writer.enqueue(b"late\n".to_vec(), Class::Audit);
    assert_eq!(
        writer.dropped(),
        DropCounts {
            audit: 1,
            ..DropCounts::default()
        }
    );
    assert_eq!(writer.queued(), (0, 0), "the reserved room is given back");
    assert!(!writer.flush(Duration::from_secs(5)));
}

#[test]
fn flushing_an_event_writer_does_not_split_the_event() {
    let sink = GatedSink::default();
    sink.gate.open();
    let (writer, worker) =
        NonBlockingWriter::spawn(sink.clone(), uniform(1024), no_notice).unwrap();
    let mut event = writer.make_writer();
    event.write_all(b"first half, ").unwrap();
    Write::flush(&mut event).unwrap();
    assert_eq!(writer.admitted(), 0, "nothing is queued before the drop");
    event.write_all(b"second half\n").unwrap();
    drop(event);
    assert!(writer.flush(Duration::from_secs(5)));
    assert_eq!(writer.admitted(), 1);
    assert_eq!(sink.text(), "first half, second half\n");
    drop(writer);
    worker.join().unwrap();
}

#[test]
fn process_writer_is_shared() {
    let a = stdout().unwrap();
    let b = stdout().unwrap();
    assert!(Arc::ptr_eq(&a.counters, &b.counters));
    assert!(a.flush(Duration::from_secs(5)));
    assert!(flush(Duration::from_secs(5)).is_ok());
}

// ── in-process: audit and WARN/ERROR reserve ────────────────────────────────

#[test]
fn audit_targets_are_named_by_their_last_segment() {
    for t in [
        "audit",
        "quorumauth.audit",
        "itinerwiz::audit",
        "a.b::audit",
    ] {
        assert!(is_audit_target(t), "{t}");
    }
    for t in ["auditor", "audit.log", "quorumauth", "my_audit", "audit::x"] {
        assert!(!is_audit_target(t), "{t}");
    }
}

/// Through the fmt layer, so the class really comes from each event's
/// metadata: with the ordinary budget exhausted, WARN and audit lines are
/// still admitted into their reserve, and audit keeps room WARN cannot take.
#[test]
fn warn_and_audit_lines_use_reserve_past_the_ordinary_budget() {
    let sink = GatedSink::default();
    let budgets = Budgets {
        other: 1_000,
        warn_or_error: 2_000,
        audit: 3_000,
    };
    let (writer, worker) = NonBlockingWriter::spawn(sink.clone(), budgets, no_notice).unwrap();
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .json()
            .with_writer(writer.clone()),
    );
    tracing::subscriber::with_default(subscriber, || {
        for seq in 0..30 {
            tracing::info!(seq, "ordinary");
        }
        tracing::info!(target: "quorumauth.audit", "audit-before-warn-storm");
        tracing::warn!("warn-marker");
        tracing::error!("error-marker");
        for _ in 0..30 {
            tracing::warn!("warn storm");
        }
        tracing::info!(target: "quorumauth.audit", "audit-after-warn-storm");
        for _ in 0..30 {
            tracing::info!(target: "quorumauth.audit", "audit storm");
        }
    });
    let dropped = writer.dropped();
    let (_, queued) = writer.queued();
    assert!(dropped.other > 0, "the ordinary budget must be exhausted");
    assert!(
        dropped.warn_or_error > 0,
        "the WARN reserve must be exhausted"
    );
    assert!(dropped.audit > 0, "the audit reserve is bounded too");
    assert!(queued <= budgets.audit, "nothing exceeds the audit cap");

    sink.gate.open();
    assert!(writer.flush(Duration::from_secs(5)));
    let messages: Vec<String> = json_events(&sink.text())
        .iter()
        .map(|v| v["fields"]["message"].as_str().unwrap().to_owned())
        .collect();
    for marker in [
        "audit-before-warn-storm",
        "warn-marker",
        "error-marker",
        "audit-after-warn-storm",
    ] {
        assert!(
            messages.iter().any(|m| m == marker),
            "{marker} must survive a full ordinary queue"
        );
    }
    assert_eq!(
        messages.len() as u64 + dropped.total(),
        30 + 1 + 2 + 30 + 1 + 30,
        "every event is written or counted dropped in its class"
    );
    drop(writer);
    worker.join().unwrap();
}

// ── in-process: the counter ─────────────────────────────────────────────────

#[test]
fn dropped_counter_reports_each_class() {
    let (writer, worker) = NonBlockingWriter::spawn(FailingSink, uniform(1024), no_notice).unwrap();
    writer.enqueue(b"a\n".to_vec(), Class::Other);
    writer.enqueue(b"b\n".to_vec(), Class::WarnOrError);
    writer.enqueue(b"c\n".to_vec(), Class::Audit);
    writer.enqueue(b"d\n".to_vec(), Class::Audit);
    assert!(writer.flush(Duration::from_secs(5)));

    let probe = MetricsProbe::default();
    let provider = SdkMeterProvider::builder()
        .with_reader(probe.reader())
        .build();
    let counters = Arc::clone(&writer.counters);
    register_dropped_counter(&provider.meter("test"), move || counters.dropped());

    assert_eq!(
        probe.dropped_by_class(&provider),
        DropCounts {
            other: 1,
            warn_or_error: 1,
            audit: 2
        }
    );
    let _ = provider.shutdown();
    drop(writer);
    worker.join().unwrap();
}

// ── subprocess: real stdout pipe, real builder wiring ───────────────────────
//
// A child process is this same test binary re-run on one `child_*` test with
// CHILD_ENV set; every `child_*` test is a no-op without it. Its stdout is a
// real pipe the parent leaves unread, which is exactly a stalled container
// log reader. Its stderr carries progress markers, written straight to the fd.

const CHILD_ENV: &str = "OTEL_BOOTSTRAP_STDOUT_PROBE";
const DEAD_ENDPOINT: &str = "http://127.0.0.1:1";
/// Long enough for any loaded CI host; a child that never reports is one
/// blocked on stdout, which is the failure under test.
const CHILD_DEADLINE: Duration = Duration::from_secs(60);
/// Pads each event to roughly 300 bytes of JSON.
const PADDING: &str = "pppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppp";

fn is_child(name: &str) -> bool {
    std::env::var(CHILD_ENV).as_deref() == Ok(name)
}

fn report(marker: &str) {
    let _ = writeln!(io::stderr(), "{marker}");
}

struct Probe {
    child: std::process::Child,
    stdin: Option<ChildStdin>,
    stderr: mpsc::Receiver<String>,
    seen: Vec<String>,
}

impl Probe {
    fn spawn(name: &str) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                &format!("stdout_log::tests::{name}"),
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, name)
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", DEAD_ENDPOINT)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let err = child.stderr.take().unwrap();
        let (tx, stderr) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            stderr,
            seen: Vec::new(),
        }
    }

    /// Read stderr until a line containing `needle`; `None` past the deadline.
    fn await_stderr(&mut self, needle: &str) -> Option<String> {
        let deadline = Instant::now() + CHILD_DEADLINE;
        loop {
            let left = deadline.checked_duration_since(Instant::now())?;
            let line = self.stderr.recv_timeout(left).ok()?;
            self.seen.push(line.clone());
            if line.contains(needle) {
                return Some(line);
            }
        }
    }

    fn expect_stderr(&mut self, needle: &str, why: &str) -> String {
        match self.await_stderr(needle) {
            Some(line) => line,
            None => panic!(
                "{why}: child never wrote {needle:?}; stderr: {:#?}",
                self.seen
            ),
        }
    }

    /// Release a child blocked in [`wait_for_parent`].
    fn resume(&mut self) {
        let mut stdin = self.stdin.take().unwrap();
        stdin.write_all(b"go\n").unwrap();
    }

    /// Read the child's stdout to EOF, within [`CHILD_DEADLINE`].
    fn drain_stdout(&mut self) -> String {
        let mut stdout = self.child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut out = String::new();
            let read = stdout.read_to_string(&mut out).map(|_| out);
            let _ = tx.send(read);
        });
        match rx.recv_timeout(CHILD_DEADLINE) {
            Ok(read) => read.unwrap(),
            Err(_) => panic!(
                "child never closed stdout within {CHILD_DEADLINE:?}; stderr: {:#?}",
                self.seen
            ),
        }
    }

    /// The child's exit status, within [`CHILD_DEADLINE`].
    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + CHILD_DEADLINE;
        // The child's stderr closes when it exits.
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.stderr.recv_timeout(left) {
                Ok(line) => self.seen.push(line),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => panic!(
                    "child did not exit within {CHILD_DEADLINE:?}; stderr: {:#?}",
                    self.seen
                ),
            }
        }
        self.child.wait().unwrap()
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn child_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Runtime::new().unwrap()
}

fn child_builder(name: &str) -> crate::TelemetryBuilder {
    crate::Telemetry::builder(name)
        .with_default_endpoint(DEAD_ENDPOINT)
        .with_export_timeout(Duration::from_millis(500))
        .with_log_format(crate::LogFormat::Json)
        .with_log_filter("info")
        .with_logs(false)
}

const FLOOD_EVENTS: u64 = 25_000;

#[test]
fn child_wiring() {
    if !is_child("child_wiring") {
        return;
    }
    let rt = child_runtime();
    let _rt = rt.enter();
    let probe = MetricsProbe::default();
    let reader = probe.reader();
    let handles = child_builder("stdout-probe-wiring")
        .with_metrics(true)
        .with_meter_provider_setup(move |b| b.with_reader(reader))
        .init()
        .unwrap();
    // About 7.5 MiB against 4 MiB of queue and a pipe nobody reads.
    for seq in 0..FLOOD_EVENTS {
        tracing::info!(seq, padding = PADDING, "flood");
    }
    tracing::warn!("warn-marker");
    tracing::info!(target: "probe.audit", "audit-marker");
    let d = probe.dropped_by_class(handles.meter_provider.as_ref().unwrap());
    report(&format!(
        "EMITTED other={} warn_or_error={} audit={}",
        d.other, d.warn_or_error, d.audit
    ));
    handles.shutdown().unwrap();
    report("SHUTDOWN-RETURNED");
    // No destructors: only shutdown's own flush stands between the queue and
    // the exit.
    std::process::exit(0);
}

/// The builder's subscriber, on a real stdout pipe whose reader has stalled:
/// logging completes, drops are counted per class through the registered
/// counter, audit and WARN lines survive the flood, the drop notice reaches
/// stdout, and shutdown writes out everything that was queued.
#[test]
fn builder_logging_never_blocks_on_stalled_stdout() {
    let mut probe = Probe::spawn("child_wiring");
    let emitted = probe.expect_stderr(
        "EMITTED",
        "logging must complete while stdout's reader is stalled",
    );
    let count = |key: &str| -> u64 {
        emitted
            .split_whitespace()
            .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
            .unwrap()
            .parse()
            .unwrap()
    };
    let (other, warn, audit) = (count("other"), count("warn_or_error"), count("audit"));
    assert!(other > 0, "the flood must overflow the queue: {emitted}");
    assert_eq!(
        (warn, audit),
        (0, 0),
        "reserved classes must not drop: {emitted}"
    );

    let out = probe.drain_stdout();
    probe.expect_stderr(
        "SHUTDOWN-RETURNED",
        "shutdown must return once the reader resumes",
    );
    let status = probe.wait();
    assert!(
        status.success(),
        "child failed: {status}; stderr: {:#?}",
        probe.seen
    );
    assert!(
        !probe
            .seen
            .iter()
            .any(|l| l.contains("were not written within")),
        "shutdown's flush must finish once the reader resumes: {:#?}",
        probe.seen
    );

    let events = json_events(&out);
    let message = |v: &serde_json::Value| v["fields"]["message"].as_str().unwrap_or("").to_owned();
    let seqs: Vec<u64> = events
        .iter()
        .filter(|v| message(v) == "flood")
        .map(|v| v["fields"]["seq"].as_u64().unwrap())
        .collect();
    // At least: a line logged by the SDK during shutdown may also be dropped.
    assert!(
        seqs.len() as u64 + other >= FLOOD_EVENTS,
        "every flood event is on stdout or counted dropped: {} written, {other} dropped",
        seqs.len()
    );
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "order must be kept");
    for marker in ["warn-marker", "audit-marker"] {
        assert!(
            events.iter().any(|v| message(v) == marker),
            "{marker} must reach stdout"
        );
    }
    // Notices are written by the writer thread as it goes, and shutdown's flush
    // reports whatever they had not reached, so together they cover every drop
    // counted before shutdown whatever the reader's timing.
    let noticed: u64 = events
        .iter()
        .filter_map(|v| v["fields"]["dropped_lines"].as_u64())
        .sum();
    assert!(
        noticed >= other,
        "the drop notice must reach stdout: noticed {noticed}, dropped {other}"
    );
}

const STALL_EVENTS: u64 = 5_000;
/// Just over the 64 KiB a pipe holds, so a stall is certain but little is
/// left to drain once the reader resumes.
const BRIEF_STALL_EVENTS: u64 = 240;

/// Block until the parent calls [`Probe::resume`].
fn wait_for_parent() {
    let mut line = String::new();
    io::stdin().read_line(&mut line).unwrap();
}

fn child_stall(name: &str, finish: impl FnOnce(crate::TelemetryHandles)) {
    child_stall_within(name, Duration::from_millis(300), STALL_EVENTS, finish);
}

fn child_stall_within(
    name: &str,
    timeout: Duration,
    events: u64,
    finish: impl FnOnce(crate::TelemetryHandles),
) {
    let rt = child_runtime();
    let _rt = rt.enter();
    let handles = child_builder(name)
        .with_metrics(false)
        .with_shutdown_timeout(timeout)
        .init()
        .unwrap();
    // Each event is about 300 bytes. The default count is about 1.5 MiB, more
    // than the pipe holds and well inside the queue.
    for seq in 0..events {
        tracing::info!(seq, padding = PADDING, "stall");
    }
    finish(handles);
    report("FINISHED");
    std::process::exit(0);
}

#[test]
fn child_shutdown_stalled() {
    if is_child("child_shutdown_stalled") {
        child_stall("stdout-probe-shutdown", |h| h.shutdown().unwrap());
    }
}

#[test]
fn child_drop_stalled() {
    if is_child("child_drop_stalled") {
        child_stall("stdout-probe-drop", drop);
    }
}

#[test]
fn child_shutdown_then_drop_stalled() {
    if is_child("child_shutdown_then_drop_stalled") {
        child_stall("stdout-probe-both", |h| {
            h.shutdown().unwrap();
            drop(h);
        });
    }
}

const AFTER_STALL: &str = "logged-after-the-stall-was-reported";
const AFTER_STALL_LINES: u64 = 20;

fn log_after_stall() {
    for seq in 0..AFTER_STALL_LINES {
        tracing::info!(seq, marker = AFTER_STALL, "after stall");
    }
}

#[test]
fn child_lines_after_shutdown_stall_reader_still_stalled() {
    if is_child("child_lines_after_shutdown_stall_reader_still_stalled") {
        child_stall("stdout-probe-after-stalled", |h| {
            h.shutdown().unwrap();
            log_after_stall();
            drop(h);
        });
    }
}

#[test]
fn child_lines_after_shutdown_stall_reader_recovers() {
    if is_child("child_lines_after_shutdown_stall_reader_recovers") {
        // Wide enough for the parent to start reading while drop waits.
        child_stall_within(
            "stdout-probe-after-recovered",
            Duration::from_secs(1),
            BRIEF_STALL_EVENTS,
            |h| {
                // The reader is unread until `resume`, so this flush times out.
                h.shutdown().unwrap();
                log_after_stall();
                report("LOGGED");
                wait_for_parent();
                drop(h);
            },
        );
    }
}

/// With the reader still stalled, the exit path must flush and, when the
/// flush cannot finish, say on stderr how many lines are lost.
fn assert_exit_path_reports_unwritten_lines(child: &str) {
    let mut probe = Probe::spawn(child);
    let lost = probe.expect_stderr(
        "were not written within",
        "a timed-out exit flush must report on stderr",
    );
    probe.expect_stderr("FINISHED", "the exit path must stay bounded");
    assert!(
        !lost.contains(" 0 queued log lines"),
        "lines were queued: {lost}"
    );
    assert!(probe.wait().success(), "stderr: {:#?}", probe.seen);
}

#[test]
fn shutdown_flushes_stdout_and_reports_what_it_could_not() {
    assert_exit_path_reports_unwritten_lines("child_shutdown_stalled");
}

#[test]
fn drop_flushes_stdout_and_reports_what_it_could_not() {
    assert_exit_path_reports_unwritten_lines("child_drop_stalled");
}

/// A stall that outlasted `shutdown()`'s flush is reported once, not again by
/// the drop that follows it.
#[test]
fn shutdown_then_drop_reports_a_stalled_reader_once() {
    let mut probe = Probe::spawn("child_shutdown_then_drop_stalled");
    probe.expect_stderr(
        "were not written within",
        "a timed-out exit flush must report on stderr",
    );
    probe.expect_stderr("FINISHED", "the exit path must stay bounded");
    let reports = probe
        .seen
        .iter()
        .filter(|l| l.contains("were not written within"))
        .count();
    assert_eq!(reports, 1, "stderr: {:#?}", probe.seen);
    assert!(probe.wait().success(), "stderr: {:#?}", probe.seen);
}

/// Lines logged after `shutdown()` reported a stall are not part of that
/// report: with the reader still stalled, drop waits for them and reports the
/// stall again.
#[test]
fn lines_logged_after_a_reported_stall_are_reported_by_drop() {
    let mut probe = Probe::spawn("child_lines_after_shutdown_stall_reader_still_stalled");
    probe.expect_stderr(
        "were not written within",
        "shutdown's flush must report the stall",
    );
    probe.expect_stderr(
        "were not written within",
        "drop must report the lines queued after that report",
    );
    probe.expect_stderr("FINISHED", "the exit path must stay bounded");
    assert!(probe.wait().success(), "stderr: {:#?}", probe.seen);
}

/// The stall `shutdown()` reported ends before drop: lines logged after it
/// must be written by drop's flush, not lost at exit.
#[test]
fn lines_logged_after_a_reported_stall_are_flushed_by_drop_once_it_recovers() {
    let mut probe = Probe::spawn("child_lines_after_shutdown_stall_reader_recovers");
    probe.expect_stderr("LOGGED", "the child must log after its shutdown");
    probe.resume();
    let out = probe.drain_stdout();
    assert!(
        probe
            .seen
            .iter()
            .any(|l| l.contains("were not written within")),
        "shutdown must have reported the stall: {:#?}",
        probe.seen
    );
    assert!(probe.wait().success(), "stderr: {:#?}", probe.seen);
    let written = out.matches(AFTER_STALL).count();
    assert_eq!(
        written,
        usize::try_from(AFTER_STALL_LINES).unwrap(),
        "every line logged after the reported stall must reach stdout"
    );
}

const LAST_LINE: &str = "LAST-QUEUED-LINE";

/// Queue 256 KiB, more than the pipe holds, then [`LAST_LINE`]: the writer is
/// blocked, so these lines are queued, not written.
fn queue_more_than_the_pipe_holds(w: &NonBlockingWriter) {
    let mut line = vec![b'x'; 1023];
    line.push(b'\n');
    for _ in 0..256 {
        w.enqueue(line.clone(), Class::Other);
    }
    w.enqueue(format!("{LAST_LINE}\n").into_bytes(), Class::Other);
}

#[test]
fn child_aborting_panic() {
    if !is_child("child_aborting_panic") {
        return;
    }
    // What a `panic = "abort"` build passes to `stdout()`.
    let w = stdout_with(true).unwrap();
    // What `panic = "abort"` does once the hook returns. The test harness
    // needs unwinding, so the abort is made explicit here; the hook under
    // test is the one `stdout_with(true)` installs.
    let hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        hook(info);
        std::process::abort();
    }));
    queue_more_than_the_pipe_holds(&w);
    panic!("probe panic");
}

#[cfg(unix)]
#[test]
fn aborting_panic_flushes_queued_lines_first() {
    use std::os::unix::process::ExitStatusExt;

    let mut probe = Probe::spawn("child_aborting_panic");
    // The panic message is printed before the flush starts; only then does
    // the reader resume.
    probe.expect_stderr("probe panic", "the child must panic");
    let out = probe.drain_stdout();
    let status = probe.wait();
    assert_eq!(status.signal(), Some(6), "child must abort: {status}");
    assert!(
        out.contains(LAST_LINE),
        "lines queued before an aborting panic must reach stdout"
    );
}

#[test]
fn child_panic_hook_returns() {
    if !is_child("child_panic_hook_returns") {
        return;
    }
    let w = stdout_with(true).unwrap();
    queue_more_than_the_pipe_holds(&w);
    assert!(panic::catch_unwind(|| panic!("probe panic")).is_err());
    // No destructors: only the hook's flush stands between the queue and the
    // exit.
    std::process::exit(0);
}

/// The hook `stdout_with(true)` installs has written the queued lines by the
/// time it returns.
#[test]
fn panic_flush_hook_returns_only_once_queued_lines_are_written() {
    let mut probe = Probe::spawn("child_panic_hook_returns");
    probe.expect_stderr("probe panic", "the child must panic");
    let out = probe.drain_stdout();
    assert!(probe.wait().success(), "stderr: {:#?}", probe.seen);
    assert!(
        out.contains(LAST_LINE),
        "lines queued before the panic must reach stdout"
    );
}

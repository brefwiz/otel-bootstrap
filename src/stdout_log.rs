// SPDX-License-Identifier: MIT
//! Non-blocking stdout sink for the `fmt` log layer.
//!
//! ## Why
//!
//! `tracing_subscriber::fmt::layer()` writes each event to stdout on the
//! thread that emitted it, while holding the stdout lock. In a container,
//! stdout is a pipe of 64 KiB read by the container runtime. When that reader
//! pauses, the pipe fills, the writing thread blocks in `write(2)` with the
//! lock held, and every other thread that logs queues behind it. A Tokio
//! worker that logs is then a worker that stops polling, so one slow log reader
//! freezes every worker of the service at once.
//!
//! ## What this does instead
//!
//! Each event is formatted on its own thread, then handed to one
//! dedicated writer thread over a FIFO queue. Only that thread ever blocks on
//! the pipe.
//!
//! - **Lossy, not back-pressured.** The queue is bounded by bytes. When it is
//!   full a new line is discarded, never waited for: back-pressure would block
//!   the logging thread, and a larger blocking buffer would only delay the
//!   same stall. This matches the OpenTelemetry batch processors, which drop
//!   on a full queue too. The OTLP log export is a separate pipeline, so a
//!   line lost here may still be exported there, but that pipeline is lossy
//!   as well and is no substitute.
//! - **Audit and WARN/ERROR lines get reserved room.** See below.
//! - **Losses are visible.** Once the writer is draining again it logs a
//!   `warn` with the number of lines dropped since the last notice, split by
//!   class, at most once per second. A flush also reports any drops not yet
//!   reported, whatever the interval, before it returns, so exit never hides
//!   them. The notice is written by the writer thread straight to the sink,
//!   outside the byte budget (it is at most one line a second plus one per
//!   flush), so it reaches stdout even when the queue it reports on is still
//!   nearly full. The cumulative totals are the `log.stdout.dropped` counter,
//!   one series per `log.stdout.class` (`audit`, `warn_or_error`, `other`).
//! - **Order is kept.** One FIFO queue and one writer: lines leave in the
//!   order they were queued, so each thread's lines stay in order, and a line
//!   is queued whole or dropped whole, never split.
//! - **The writer survives a panicking layer.** The notice runs the whole
//!   subscriber stack on the writer thread, user layers included; a panic
//!   there is caught, the counts go to stderr, and draining continues.
//! - **Exit flushes, and says when it could not.** [`flush`] waits, bounded,
//!   until every line queued before it is written; `TelemetryHandles::shutdown`
//!   and its `Drop` call it. When the reader is still stalled at the deadline,
//!   the number of lines and bytes left unwritten, and the drop totals, are
//!   written to stderr, which does not go through this queue. A build with
//!   `panic = "abort"` cannot run destructors on a panic, so there a panic
//!   hook flushes before the process aborts. With unwinding, a panic that
//!   ends the process unwinds through the handles' `Drop`.
//!
//! The writer thread lives as long as the process: the tracing subscriber is
//! global and outlives the handles, so a writer that stopped when the handles
//! were dropped would silently lose every line logged after that point.
//!
//! ## Audit and WARN/ERROR lines
//!
//! Services log audit events (mint, rotate, revoke, erase) as tracing events
//! on a target whose last segment is `audit` (`quorumauth.audit`,
//! `itinerwiz::audit`, `audit`), and for some of them the log stream is the
//! only record that reaches the platform. Dropping those lines on the same
//! terms as request chatter would lose records that exist nowhere else.
//!
//! Making them lossless is not possible without one of two things this sink
//! exists to rule out: blocking the thread that logged, or unbounded memory
//! (an OOM kill loses every queued line, audit included, plus the process).
//! So they get priority instead, never blocking:
//!
//! - Ordinary lines are admitted while the queue holds at most 4 MiB.
//! - WARN and ERROR lines may also use the next 512 KiB.
//! - Audit lines, at any level, may use the next 1 MiB, of which the last
//!   512 KiB nothing else can take.
//!
//! A reader stall that floods the queue with ordinary lines therefore still
//! leaves room for about a thousand audit lines of 500 bytes, and a WARN
//! storm cannot take the last 512 KiB from them. Drops are counted per class,
//! so `log.stdout.dropped{log.stdout.class="audit"}` is an alert that fires
//! on the exact loss that matters.
//!
//! **Residual risk, plainly.** Audit lines can still be lost from stdout: a
//! stall long enough to fill the audit reserve drops them (counted, and
//! reported once draining resumes), and a process killed outright
//! (`SIGKILL`, OOM, abort with the reader still stalled past the bounded
//! flush) loses whatever was queued, up to 5 MiB. stdout is a log
//! stream, not an audit trail: an audit record that must not be lost has to
//! be written to a durable audit sink, synchronously, by the service that
//! owns it.

use std::cell::{Cell, RefCell};
use std::io::{self, Write};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use opentelemetry::KeyValue;
use tracing::{Level, Metadata};
use tracing_subscriber::fmt::MakeWriter;

/// Bytes the queue may hold before ordinary lines are dropped.
///
/// Sized to ride out a reader pause of several seconds at a busy service's
/// log rate, and small against a container memory limit.
const QUEUE_BUDGET_BYTES: usize = 4 * 1024 * 1024;

/// Extra room, past [`QUEUE_BUDGET_BYTES`], that WARN and ERROR lines may use.
const WARN_RESERVE_BYTES: usize = 512 * 1024;

/// Extra room, past [`QUEUE_BUDGET_BYTES`], that audit lines may use.
const AUDIT_RESERVE_BYTES: usize = 1024 * 1024;

/// Minimum interval between two dropped-lines notices.
const NOTICE_INTERVAL: Duration = Duration::from_secs(1);

/// How long an aborting panic waits for queued lines to be written.
const PANIC_FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

/// Admission class of a line: decides how much of the queue it may use and
/// which drop counter it lands in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Other,
    WarnOrError,
    Audit,
}

impl Class {
    const ALL: [Self; 3] = [Self::Other, Self::WarnOrError, Self::Audit];

    fn of(meta: &Metadata<'_>) -> Self {
        if is_audit_target(meta.target()) {
            Self::Audit
        } else if *meta.level() <= Level::WARN {
            Self::WarnOrError
        } else {
            Self::Other
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Other => "other",
            Self::WarnOrError => "warn_or_error",
            Self::Audit => "audit",
        }
    }
}

/// `audit`, `quorumauth.audit`, `itinerwiz::audit`: the last segment names it.
fn is_audit_target(target: &str) -> bool {
    target == "audit" || target.ends_with(".audit") || target.ends_with("::audit")
}

/// Queue size, in bytes, up to which each class is admitted.
#[derive(Clone, Copy, Debug)]
struct Budgets {
    other: usize,
    warn_or_error: usize,
    audit: usize,
}

impl Budgets {
    const PROCESS: Self = Self {
        other: QUEUE_BUDGET_BYTES,
        warn_or_error: QUEUE_BUDGET_BYTES + WARN_RESERVE_BYTES,
        audit: QUEUE_BUDGET_BYTES + AUDIT_RESERVE_BYTES,
    };

    fn cap(self, class: Class) -> usize {
        match class {
            Class::Other => self.other,
            Class::WarnOrError => self.warn_or_error,
            Class::Audit => self.audit,
        }
    }
}

/// Lines dropped, by class.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DropCounts {
    other: u64,
    warn_or_error: u64,
    audit: u64,
}

impl DropCounts {
    fn get(self, class: Class) -> u64 {
        match class {
            Class::Other => self.other,
            Class::WarnOrError => self.warn_or_error,
            Class::Audit => self.audit,
        }
    }

    fn total(self) -> u64 {
        self.other + self.warn_or_error + self.audit
    }

    fn since(self, earlier: Self) -> Self {
        Self {
            other: self.other - earlier.other,
            warn_or_error: self.warn_or_error - earlier.warn_or_error,
            audit: self.audit - earlier.audit,
        }
    }
}

enum Msg {
    Line { bytes: Vec<u8>, class: Class },
    Flush(mpsc::SyncSender<()>),
}

#[derive(Default)]
struct Counters {
    queued_bytes: AtomicUsize,
    queued_lines: AtomicUsize,
    /// Lines ever queued; never decreases.
    admitted_lines: AtomicU64,
    dropped: [AtomicU64; 3],
}

impl Counters {
    fn drop_line(&self, class: Class) {
        self.dropped[class as usize].fetch_add(1, Ordering::Relaxed);
    }

    fn dropped(&self) -> DropCounts {
        let get = |c: Class| self.dropped[c as usize].load(Ordering::Relaxed);
        DropCounts {
            other: get(Class::Other),
            warn_or_error: get(Class::WarnOrError),
            audit: get(Class::Audit),
        }
    }

    /// Reserve `len` bytes if the queue then holds at most `cap`. A refusal
    /// leaves the counter untouched.
    fn admit(&self, len: usize, cap: usize) -> bool {
        let mut queued = self.queued_bytes.load(Ordering::Acquire);
        loop {
            let Some(total) = queued.checked_add(len).filter(|total| *total <= cap) else {
                return false;
            };
            match self.queued_bytes.compare_exchange_weak(
                queued,
                total,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(current) => queued = current,
            }
        }
    }

    fn release(&self, len: usize) {
        self.queued_bytes.fetch_sub(len, Ordering::AcqRel);
        self.queued_lines.fetch_sub(1, Ordering::AcqRel);
    }
}

thread_local! {
    static ON_WRITER_THREAD: Cell<bool> = const { Cell::new(false) };
    /// Lines the writer thread itself logged (the dropped-lines notice) since
    /// it last wrote them to the sink. They bypass the queue and its budget.
    static OWN_LINES: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
}

fn on_writer_thread() -> bool {
    ON_WRITER_THREAD.with(Cell::get)
}

/// Reports lines dropped since the previous report, on the writer thread.
type Notice = fn(DropCounts);

/// A [`MakeWriter`] whose writes never block on the underlying sink.
#[derive(Clone)]
pub(crate) struct NonBlockingWriter {
    tx: Sender<Msg>,
    counters: Arc<Counters>,
    budgets: Budgets,
}

impl NonBlockingWriter {
    /// Start the writer thread draining into `sink`. It exits once every
    /// clone of the returned writer is dropped.
    fn spawn<W: Write + Send + 'static>(
        sink: W,
        budgets: Budgets,
        notice: Notice,
    ) -> io::Result<(Self, JoinHandle<()>)> {
        let (tx, rx) = mpsc::channel();
        let counters = Arc::new(Counters::default());
        let worker_counters = Arc::clone(&counters);
        let worker = std::thread::Builder::new()
            .name("otel-bootstrap-stdout".into())
            .spawn(move || drain(&rx, sink, &worker_counters, notice))?;
        Ok((
            Self {
                tx,
                counters,
                budgets,
            },
            worker,
        ))
    }

    fn enqueue(&self, line: Vec<u8>, class: Class) {
        let len = line.len();
        if len == 0 {
            return;
        }
        // The writer thread's own lines (the dropped-lines notice) are exempt
        // from the budget: a notice dropped because the queue it reports on
        // is still full would report nothing. They are written by the writer
        // itself, straight after the notice returns.
        if on_writer_thread() {
            OWN_LINES.with(|own| own.borrow_mut().push(line));
            return;
        }
        let c = &self.counters;
        // Admission is one compare-and-swap against the class's cap, so a
        // refused line never raises the counter that other classes are
        // admitted against.
        if !c.admit(len, self.budgets.cap(class)) {
            c.drop_line(class);
            return;
        }
        // Counted before the send, so the writer cannot release it first. A
        // send can only fail if the writer thread is gone, and then the line
        // is lost all the same.
        c.queued_lines.fetch_add(1, Ordering::AcqRel);
        c.admitted_lines.fetch_add(1, Ordering::AcqRel);
        if self.tx.send(Msg::Line { bytes: line, class }).is_err() {
            c.release(len);
            c.drop_line(class);
        }
    }

    /// Wait until every line queued before this call is written, or until
    /// `timeout`. Returns whether the queue drained in time.
    fn flush(&self, timeout: Duration) -> bool {
        let (ack, done) = mpsc::sync_channel(1);
        self.tx.send(Msg::Flush(ack)).is_ok() && done.recv_timeout(timeout).is_ok()
    }

    fn dropped(&self) -> DropCounts {
        self.counters.dropped()
    }

    /// Lines and bytes queued but not yet written.
    fn queued(&self) -> (usize, usize) {
        (
            self.counters.queued_lines.load(Ordering::Acquire),
            self.counters.queued_bytes.load(Ordering::Acquire),
        )
    }

    /// Lines ever queued: grows whenever a line is admitted, never shrinks.
    fn admitted(&self) -> u64 {
        self.counters.admitted_lines.load(Ordering::Acquire)
    }

    /// The state a flush that timed out reports: the lines admitted so far,
    /// then the report on what is left unwritten.
    ///
    /// `admitted` is read first and the report's counts after, and `enqueue`
    /// raises the queued count before the admitted one, so every line the
    /// returned mark covers is also covered by the report. A line queued
    /// after the mark is not covered by it, whether or not the report counts
    /// it. `between` runs between the two reads.
    fn stall(&self, timeout: Duration, between: impl FnOnce()) -> (u64, String) {
        let mark = self.admitted();
        between();
        (mark, self.unflushed_report(timeout))
    }

    /// What a flush that timed out left behind, for stderr.
    fn unflushed_report(&self, timeout: Duration) -> String {
        let (lines, bytes) = self.queued();
        let d = self.dropped();
        format!(
            "otel-bootstrap: stdout log reader stalled: {lines} queued log lines \
             ({bytes} bytes) were not written within {timeout:?} and are lost if \
             the process exits now; {} lines were dropped earlier ({} audit, {} \
             warn/error)",
            d.total(),
            d.audit,
            d.warn_or_error,
        )
    }
}

impl<'a> MakeWriter<'a> for NonBlockingWriter {
    type Writer = EventWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        EventWriter {
            owner: self,
            buf: Vec::new(),
            class: Class::Other,
        }
    }

    fn make_writer_for(&'a self, meta: &Metadata<'_>) -> Self::Writer {
        EventWriter {
            owner: self,
            buf: Vec::new(),
            class: Class::of(meta),
        }
    }
}

/// Collects one event and queues it whole when dropped, so an event is never
/// split across queue entries however many `write` calls produce it.
pub(crate) struct EventWriter<'a> {
    owner: &'a NonBlockingWriter,
    buf: Vec<u8>,
    class: Class,
}

impl Write for EventWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for EventWriter<'_> {
    fn drop(&mut self) {
        self.owner
            .enqueue(std::mem::take(&mut self.buf), self.class);
    }
}

fn drain<W: Write>(rx: &Receiver<Msg>, mut sink: W, counters: &Counters, notice: Notice) {
    ON_WRITER_THREAD.with(|on| on.set(true));
    let mut reported = DropCounts::default();
    let mut last_notice: Option<Instant> = None;
    loop {
        match rx.recv_timeout(NOTICE_INTERVAL) {
            Ok(Msg::Line { bytes, class }) => {
                // A line the sink refused is as lost as one never queued.
                if sink.write_all(&bytes).is_err() {
                    counters.drop_line(class);
                }
                counters.release(bytes.len());
            }
            Ok(Msg::Flush(ack)) => {
                // Every line queued before the flush is written by now. Drops
                // not yet reported are reported before the ack, whatever the
                // interval, so a process that exits on the ack has said so.
                let dropped = counters.dropped();
                if dropped.total() > reported.total() {
                    report_drops(&mut sink, notice, dropped.since(reported));
                    reported = dropped;
                    last_notice = Some(Instant::now());
                }
                let _ = sink.flush();
                let _ = ack.send(());
                continue;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let dropped = counters.dropped();
        if dropped.total() > reported.total()
            && last_notice.is_none_or(|t| t.elapsed() >= NOTICE_INTERVAL)
        {
            report_drops(&mut sink, notice, dropped.since(reported));
            reported = dropped;
            last_notice = Some(Instant::now());
        }
    }
    let _ = sink.flush();
}

/// Run `notice` and write what it logged to `sink`.
fn report_drops<W: Write>(sink: &mut W, notice: Notice, delta: DropCounts) {
    // The notice runs every layer of the subscriber, user layers included,
    // on this thread. A panic there must not end the only thread that
    // writes stdout.
    if panic::catch_unwind(AssertUnwindSafe(|| notice(delta))).is_err() {
        let _ = writeln!(
            io::stderr(),
            "otel-bootstrap: {} stdout log lines dropped ({} audit, {} warn/error); \
             the dropped-lines notice panicked",
            delta.total(),
            delta.audit,
            delta.warn_or_error,
        );
    }
    let own = OWN_LINES.with(|own| std::mem::take(&mut *own.borrow_mut()));
    for line in own {
        let _ = sink.write_all(&line);
    }
}

/// Logged from the writer thread, so it reaches stdout in the configured
/// format and the OTLP log export like any other event.
fn warn_dropped(d: DropCounts) {
    tracing::warn!(
        dropped_lines = d.total(),
        dropped_audit_lines = d.audit,
        dropped_warn_or_error_lines = d.warn_or_error,
        "stdout log reader fell behind: lines were dropped rather than block the threads that logged them"
    );
}

static STDOUT: OnceLock<NonBlockingWriter> = OnceLock::new();

/// The process-wide non-blocking stdout writer, started on first use.
pub(crate) fn stdout() -> io::Result<NonBlockingWriter> {
    stdout_with(cfg!(panic = "abort"))
}

/// [`stdout`] with the build's panic strategy as an argument:
/// `panic_abort` installs the panic hook that flushes before the abort.
fn stdout_with(panic_abort: bool) -> io::Result<NonBlockingWriter> {
    if let Some(w) = STDOUT.get() {
        return Ok(w.clone());
    }
    // A racing loser's writer is dropped here and its thread exits.
    let (w, _worker) = NonBlockingWriter::spawn(io::stdout(), Budgets::PROCESS, warn_dropped)?;
    let w = STDOUT.get_or_init(|| w).clone();
    if panic_abort {
        install_panic_flush();
    }
    Ok(w)
}

/// Wait, at most `timeout`, for stdout lines queued so far to be written.
///
/// `Ok` when they were written. When they were not, what is left unwritten
/// is reported on stderr, which does not go through the queue: at exit nothing
/// else would record that those lines were lost. That report covers every
/// line queued up to the count returned in `Err`, which is a point a later
/// [`admitted`] can be compared with. Trivially `Ok` when the stdout writer was
/// never started.
pub(crate) fn flush(timeout: Duration) -> Result<(), u64> {
    let Some(w) = STDOUT.get() else {
        return Ok(());
    };
    if w.flush(timeout) {
        return Ok(());
    }
    let (covered, report) = w.stall(timeout, || {});
    let _ = writeln!(io::stderr(), "{report}");
    Err(covered)
}

/// Lines ever queued on the process-wide stdout writer; `0` before it starts.
/// A caller that remembers this at a stall can tell later whether anything
/// has been logged since.
pub(crate) fn admitted() -> u64 {
    STDOUT.get().map_or(0, NonBlockingWriter::admitted)
}

/// Register the cumulative dropped-lines counter on `meter`.
pub(crate) fn install_metrics(meter: &opentelemetry::metrics::Meter) {
    register_dropped_counter(meter, || {
        STDOUT
            .get()
            .map(NonBlockingWriter::dropped)
            .unwrap_or_default()
    });
}

fn register_dropped_counter(
    meter: &opentelemetry::metrics::Meter,
    read: impl Fn() -> DropCounts + Send + Sync + 'static,
) {
    meter
        .u64_observable_counter("log.stdout.dropped")
        .with_unit("{line}")
        .with_description(
            "Log lines discarded because stdout's reader fell behind and the \
             bounded queue was full, by log.stdout.class (audit, warn_or_error, \
             other). They were not written to stdout.",
        )
        .with_callback(move |o| {
            let d = read();
            for class in Class::ALL {
                o.observe(
                    d.get(class),
                    &[KeyValue::new("log.stdout.class", class.label())],
                );
            }
        })
        .build();
}

/// Flush queued lines from the panic hook. Installed only under
/// `panic = "abort"`, where no destructor runs after the hook; with unwinding
/// a caught panic would otherwise stall the panicking thread on a slow reader.
fn install_panic_flush() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            previous(info);
            // The writer thread cannot wait for itself to drain.
            if !on_writer_thread() {
                let _ = flush(PANIC_FLUSH_TIMEOUT);
            }
        }));
    });
}

#[cfg(test)]
mod tests;

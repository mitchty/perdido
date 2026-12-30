use std::io::IsTerminal;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use color_eyre::eyre::Result;
use console::Term;
use indicatif::ProgressState;
use tokio::task::JoinHandle;
use tracing::field::Empty;
use tracing::{Span, info_span, warn};
use tracing_indicatif::IndicatifLayer;
use tracing_indicatif::filter::IndicatifFilter;
use tracing_indicatif::span_ext::IndicatifSpanExt;
use tracing_indicatif::style::ProgressStyle;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::phase::Phase;
use crate::stats::Stats;

/// How many vm rows are drawn when the terminal's height can't be found out.
const FALLBACK_VM_ROWS: u16 = 16;

/// Lines of the terminal not given to vm rows, the header, the footer saying
/// how many vms there are no row for, a few log lines and the shell prompt.
const RESERVED_LINES: u16 = 6;

/// How many vms get a row, `requested` if it was asked for, otherwise what
/// fits in a terminal `height` lines tall. Always at least one.
fn vm_rows(requested: Option<u16>, height: Option<u16>) -> u16 {
    requested
        .or_else(|| height.map(|height| height.saturating_sub(RESERVED_LINES)))
        .unwrap_or(FALLBACK_VM_ROWS)
        .max(1)
}

/// How often the counters in the header are brought up to date.
const HEADER_REFRESH: Duration = Duration::from_millis(500);

/// Install the global tracing subscriber so log lines scroll above the live
/// progress bars instead of clobbering them.
///
/// # Errors
/// Fails if the `RUST_LOG` filter is invalid or a global subscriber is already
/// installed.
///
/// `max_rows` is how many vms get a row, by default as many as fit in the
/// terminal as it is now. Vms past that are counted in a footer.
pub fn init(max_rows: Option<u16>) -> Result<()> {
    let height = Term::stderr().size_checked().map(|(rows, _)| rows);
    let rows = vm_rows(max_rows, height);
    // The header is a bar like the vms' are, and has to be one of the ones
    // drawn.
    let indicatif = IndicatifLayer::new()
        .with_progress_style(vm_style()?)
        .with_max_progress_bars(u64::from(rows) + 1, Some(footer_style()?));

    // RUST_LOG only filters log lines. Bars are opt in per span, otherwise
    // kube's debug http spans each grow a bar and bury the vm ones.
    let logs = tracing_subscriber::fmt::layer()
        .with_writer(indicatif.get_stderr_writer())
        .with_filter(
            EnvFilter::builder()
                .with_default_directive(tracing::Level::INFO.into())
                .from_env()?,
        );

    tracing_subscriber::registry()
        .with(logs)
        .with(indicatif.with_filter(IndicatifFilter::new(false)))
        .try_init()?;

    if let Some(why) = bars_hidden_because(
        std::io::stderr().is_terminal(),
        std::env::var("TERM").ok().as_deref(),
    ) {
        warn!("live view disabled, {why}");
    }
    Ok(())
}

/// Why indicatif won't draw any bars, it silently hides them unless stderr is
/// a terminal and `TERM` is something other than unset or `dumb`.
fn bars_hidden_because(stderr_is_terminal: bool, term: Option<&str>) -> Option<&'static str> {
    if !stderr_is_terminal {
        Some("stderr is not a terminal, something between you and hvmstress is piping it")
    } else if term.is_none_or(|term| term.is_empty() || term == "dumb") {
        Some("TERM is unset or dumb")
    } else {
        None
    }
}

/// A time as whole hours, minutes and seconds, ie `3s` or `1h 2m 3s`. Unlike
/// indicatif's own elapsed it stays exact however long a run goes on for.
pub fn elapsed_text(elapsed: Duration) -> String {
    humantime::format_duration(Duration::from_secs(elapsed.as_secs())).to_string()
}

/// Teach a style the `{elapsed_hms}` key, how long its bar has been going.
fn with_elapsed(style: ProgressStyle) -> ProgressStyle {
    style.with_key(
        "elapsed_hms",
        |state: &ProgressState, writer: &mut dyn std::fmt::Write| {
            write!(writer, "{}", elapsed_text(state.elapsed())).ok();
        },
    )
}

/// What a vm's bar looks like until it has a clock of its own.
fn vm_style() -> Result<ProgressStyle> {
    Ok(ProgressStyle::with_template("{spinner} {wide_msg}")?)
}

/// The line under the vm rows when some vms have no row to show them in.
fn footer_style() -> Result<ProgressStyle> {
    Ok(ProgressStyle::with_template(
        "...and {pending_progress_bars} more vms with no row, --max-rows sets how many get one",
    )?)
}

/// How long a vm has been in its current phase. The run's own time is up in
/// the header, so a bar's own age is no use to show next to every vm.
#[derive(Debug, Clone)]
struct PhaseClock {
    began: Instant,
    /// When the phase started, in milliseconds after `began`. Atomic so the
    /// bar's draw thread can read it while the vm's task moves it on.
    phase_started_ms: Arc<AtomicU64>,
}

impl PhaseClock {
    fn new() -> Self {
        Self {
            began: Instant::now(),
            phase_started_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    /// A new phase starts now.
    fn restart(&self) {
        let now = u64::try_from(self.began.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.phase_started_ms.store(now, Ordering::Relaxed);
    }

    fn elapsed(&self) -> Duration {
        self.began.elapsed().saturating_sub(Duration::from_millis(
            self.phase_started_ms.load(Ordering::Relaxed),
        ))
    }

    /// A bar style that ends with the time in the current phase.
    fn style(&self) -> Result<ProgressStyle> {
        let clock = self.clone();
        Ok(
            ProgressStyle::with_template("{spinner} {wide_msg} {phase_elapsed}")?.with_key(
                "phase_elapsed",
                move |_: &ProgressState, writer: &mut dyn std::fmt::Write| {
                    write!(writer, "{}", elapsed_text(clock.elapsed())).ok();
                },
            ),
        )
    }
}

/// The line at the top of the live view, with what the whole run is up to.
/// There is nothing to count down to when a run only ends when it is stopped.
pub fn header() -> Result<Span> {
    let span = info_span!("hvmstress", indicatif.pb_show = Empty);
    span.pb_set_style(&with_elapsed(ProgressStyle::with_template(
        "{spinner} hvmstress {msg} {elapsed_hms}",
    )?));
    span.pb_start();
    Ok(span)
}

/// Keep the header's text current until the returned task is aborted.
pub fn keep_header_current(header: Span, stats: Arc<Stats>) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            header.pb_set_message(&stats.header_line());
            tokio::time::sleep(HEADER_REFRESH).await;
        }
    })
}

/// A single VM's live bar, showing the phase it is in and the phase after it.
#[derive(Debug, Clone)]
pub struct VmView {
    name: String,
    span: Span,
    phase: PhaseClock,
}

impl VmView {
    /// Start a bar for the VM called `name`, with no parent so bars stay flat.
    /// The time it shows is how long the VM has been in its current phase.
    pub fn new(name: impl Into<String>) -> Self {
        let name = name.into();
        let phase = PhaseClock::new();
        let span = info_span!(parent: None, "vm", vm = %name, indicatif.pb_show = Empty);
        // A style that can't be built only costs the clock, the bar still
        // works with the layer's default.
        if let Ok(style) = phase.style() {
            span.pb_set_style(&style);
        }
        span.pb_start();
        span.pb_set_message(&format!("{name:<8} starting"));
        Self { name, span, phase }
    }

    /// The name this VM was started with.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The span to `.instrument()` this VM's work with so log lines carry it.
    pub fn span(&self) -> &Span {
        &self.span
    }

    /// Update the bar to show `phase` and the phase `next`, if there is one.
    pub fn set_phase(&self, phase: Phase, next: Option<Phase>) {
        let next = next.map_or("-", Phase::name);
        self.phase.restart();
        self.span
            .pb_set_message(&format!("{:<8} {phase} -> {next}", self.name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_time_counts_hours_minutes_and_seconds_without_fractions() {
        let text = |secs: f64| elapsed_text(Duration::from_secs_f64(secs));
        assert_eq!(text(0.0), "0s");
        assert_eq!(text(59.9), "59s");
        assert_eq!(text(61.0), "1m 1s");
        assert_eq!(text(3_723.4), "1h 2m 3s");
        assert_eq!(text(90_000.0), "1day 1h");
    }

    #[test]
    fn the_phase_clock_starts_over_with_each_phase() {
        let clock = PhaseClock::new();
        std::thread::sleep(Duration::from_millis(40));
        let first = clock.elapsed();
        assert!(first >= Duration::from_millis(40));

        clock.restart();
        assert!(clock.elapsed() < first);
        std::thread::sleep(Duration::from_millis(10));
        assert!(clock.elapsed() >= Duration::from_millis(10));
    }

    #[test]
    fn a_clone_of_the_clock_sees_the_phase_change() {
        let clock = PhaseClock::new();
        let seen_by_the_bar = clock.clone();
        std::thread::sleep(Duration::from_millis(30));
        clock.restart();
        assert!(seen_by_the_bar.elapsed() < Duration::from_millis(30));
    }

    #[test]
    fn rows_fit_the_terminal_less_what_isnt_for_vms() {
        assert_eq!(vm_rows(None, Some(40)), 40 - RESERVED_LINES);
        assert_eq!(vm_rows(None, Some(24)), 24 - RESERVED_LINES);
    }

    #[test]
    fn a_tiny_terminal_still_gets_a_row() {
        assert_eq!(vm_rows(None, Some(RESERVED_LINES)), 1);
        assert_eq!(vm_rows(None, Some(0)), 1);
    }

    #[test]
    fn without_knowing_the_height_there_is_a_fixed_number_of_rows() {
        assert_eq!(vm_rows(None, None), FALLBACK_VM_ROWS);
    }

    #[test]
    fn asking_for_rows_beats_the_terminal() {
        assert_eq!(vm_rows(Some(50), Some(24)), 50);
        assert_eq!(vm_rows(Some(2), None), 2);
    }

    #[test]
    fn the_footer_style_is_valid() {
        assert!(footer_style().is_ok());
    }

    #[test]
    fn bars_need_a_terminal_and_a_real_term() {
        assert_eq!(bars_hidden_because(true, Some("xterm-256color")), None);
        assert!(bars_hidden_because(false, Some("xterm-256color")).is_some());
        assert!(bars_hidden_because(true, Some("dumb")).is_some());
        assert!(bars_hidden_because(true, Some("")).is_some());
        assert!(bars_hidden_because(true, None).is_some());
    }
}

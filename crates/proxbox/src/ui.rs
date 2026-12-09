//! Human output of the CLI: marks, colours, spinners, tables and prompts.
//!
//! Command handlers pick a component here instead of printing. Results
//! scripts read (box IDs, tables, JSON) go to stdout; everything else goes to
//! stderr. Colour and spinners appear only on a terminal, never with
//! `NO_COLOR` set or `TERM=dumb`, and the marks (`✓`, `✗`, `!`) stay when
//! colour is off, so nothing depends on colour alone. Output of commands in
//! a box never passes through here: it is data.

use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const GREEN: &str = "92";
const RED: &str = "91";
const YELLOW: &str = "93";
const CYAN: &str = "96";
const DIM: &str = "38;5;245";
const BOLD: &str = "1";

/// Braille spinner frames.
const FRAMES: [&str; 7] = ["⢄", "⢂", "⢁", "⡁", "⡈", "⡐", "⡠"];

/// The help palette: the same colours as the rest of the output. Clap turns
/// colour off by itself when the output is not a terminal or `NO_COLOR` is
/// set.
pub const HELP_STYLES: clap::builder::Styles = {
    use clap::builder::styling::AnsiColor;
    clap::builder::Styles::styled()
        .header(AnsiColor::BrightCyan.on_default().bold())
        .usage(AnsiColor::BrightCyan.on_default().bold())
        .literal(AnsiColor::BrightWhite.on_default().bold())
        .placeholder(AnsiColor::BrightBlack.on_default())
        .error(AnsiColor::BrightRed.on_default().bold())
        .valid(AnsiColor::BrightGreen.on_default())
        .invalid(AnsiColor::BrightYellow.on_default())
};

/// Shown under the top-level help.
pub const EXAMPLES: &str = "Examples:
  proxbox login https://pve1.example.com:8009
  proxbox create --name build
  proxbox exec build uname -a
  proxbox push build ./src.tar.gz /root/
  proxbox list
  proxbox delete build";

/// Shown under `proxbox exec --help`.
pub const EXEC_EXAMPLES: &str = "Examples:
  proxbox exec build uname -a
  proxbox exec -it build bash
  proxbox exec build sh -c 'make && make test'
  proxbox exec --timeout 60 --user nobody build ./job
  echo hello | proxbox exec build cat";

#[derive(Clone, Copy)]
enum Stream {
    Out,
    Err,
}

/// True when `stream` is a terminal that takes colour and cursor control.
fn capable(stream: Stream) -> bool {
    let tty = match stream {
        Stream::Out => std::io::stdout().is_terminal(),
        Stream::Err => std::io::stderr().is_terminal(),
    };
    tty && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
        && std::env::var("TERM").map_or(true, |term| term != "dumb")
}

/// True when stdout is a terminal: results a script would read can then be
/// left to the human summary on stderr.
pub fn stdout_is_terminal() -> bool {
    std::io::stdout().is_terminal()
}

fn paint(stream: Stream, code: &str, text: &str) -> String {
    if capable(stream) { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_owned() }
}

fn err(code: &str, text: &str) -> String {
    paint(Stream::Err, code, text)
}

/// Text from outside (box names, images, paths, node errors) with control
/// characters replaced, so it cannot move the cursor, set colours or the
/// window title of the user's terminal.
fn clean(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { '?' } else { c }).collect()
}

/// `GLYPH text`, the shape of every result line.
fn mark(code: &str, glyph: &str, text: &str) {
    eprintln!("{} {}", err(code, glyph), err(BOLD, &clean(text)));
}

/// `✓ text`: an operation that finished.
pub fn success(text: &str) {
    mark(GREEN, "✓", text);
}

/// `✗ text`: one part of an operation that failed.
pub fn failure(text: &str) {
    mark(RED, "✗", text);
}

/// `! text`: something to read before going on.
pub fn warning(text: &str) {
    mark(YELLOW, "!", text);
}

/// An indented `label  value` row under a result.
pub fn detail(label: &str, value: &str) {
    eprintln!("  {} {}", err(DIM, &format!("{:<11}", clean(label))), clean(value));
}

/// An indented, dimmed note.
pub fn hint(text: &str) {
    eprintln!("  {}", err(DIM, &clean(text)));
}

/// An indented command the user can copy.
pub fn next(command: &str) {
    eprintln!("  {} {}", err(DIM, "$"), err(CYAN, &clean(command)));
}

/// The error that ends a command, with a next step for the common ones.
pub fn error(e: &anyhow::Error) {
    let text = clean(&format!("{e:#}"));
    if capable(Stream::Err) {
        eprintln!("{} {}", err(RED, "✗"), err(BOLD, &text));
    } else {
        eprintln!("error: {text}");
    }
    if text.contains("not logged in") {
        next("proxbox login https://NODE:8009");
    }
}

/// Asks a yes/no question; the default is no.
pub fn confirm(question: &str) -> anyhow::Result<bool> {
    let answer = ask(&format!("{question} {}", err(DIM, "[y/N]")))?;
    Ok(matches!(answer.as_str(), "y" | "Y" | "yes"))
}

/// Asks for one line of text.
pub fn ask(question: &str) -> anyhow::Result<String> {
    eprint!("{} {} ", err(CYAN, "?"), err(BOLD, question));
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_owned())
}

/// Asks for a secret without echoing it.
pub fn ask_secret(question: &str) -> anyhow::Result<String> {
    let prompt = format!("{} {} ", err(CYAN, "?"), err(BOLD, question));
    Ok(rpassword::prompt_password(prompt)?)
}

/// Raw output for stdout: JSON, IDs.
pub fn data(text: &str) {
    out(text);
}

/// Writes one line to stdout. When the reader has gone, as after `| head`
/// or `| grep -q`, the program ends quietly with status 0, as other Unix
/// tools do; `println!` would panic there instead.
fn out(text: &str) {
    use std::io::Write;
    if let Err(e) = writeln!(std::io::stdout().lock(), "{text}") {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        eprintln!("error: cannot write to standard output: {e}");
        std::process::exit(1);
    }
}

/// How a table cell looks.
#[derive(Clone, Copy)]
pub enum Tone {
    Plain,
    Accent,
    Dim,
    Good,
    Warn,
    Bad,
}

pub struct Cell {
    pub text: String,
    pub tone: Tone,
}

impl Cell {
    pub fn new(text: impl Into<String>, tone: Tone) -> Self {
        Self { text: clean(&text.into()), tone }
    }
}

/// A table on stdout. Padding is worked out before colour, so columns line
/// up with and without it.
pub fn table(headers: &[&str], rows: &[Vec<Cell>]) {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.text.chars().count());
        }
    }
    let render = |cells: Vec<(String, &str)>| {
        let last = cells.len().saturating_sub(1);
        let line: Vec<String> = cells
            .iter()
            .zip(&widths)
            .enumerate()
            .map(|(i, ((text, code), width))| {
                let padded = if i == last { text.clone() } else { format!("{text:<width$}") };
                if code.is_empty() { padded } else { paint(Stream::Out, code, &padded) }
            })
            .collect();
        out(&line.join("  "));
    };
    render(headers.iter().map(|h| ((*h).to_owned(), DIM)).collect());
    for row in rows {
        render(
            row.iter()
                .map(|cell| {
                    let code = match cell.tone {
                        Tone::Plain => "",
                        Tone::Accent => CYAN,
                        Tone::Dim => DIM,
                        Tone::Good => GREEN,
                        Tone::Warn => YELLOW,
                        Tone::Bad => RED,
                    };
                    (cell.text.clone(), code)
                })
                .collect(),
        );
    }
}

/// A dimmed summary line under a table, on stderr.
pub fn footer(text: &str) {
    eprintln!("{}", err(DIM, text));
}

/// Bytes as 512 B, 20.4 KB, 3.1 MB or 1.2 GB.
pub fn bytes(n: u64) -> String {
    #[allow(clippy::cast_precision_loss)] // display only
    let f = n as f64;
    match n {
        0..1_000 => format!("{n} B"),
        1_000..1_000_000 => format!("{:.1} KB", f / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1} MB", f / 1e6),
        _ => format!("{:.1} GB", f / 1e9),
    }
}

/// Elapsed time as 0.8s, 12s or 2m 05s.
pub fn elapsed(d: Duration) -> String {
    let secs = d.as_secs();
    match secs {
        0..10 => format!("{:.1}s", d.as_secs_f64()),
        10..60 => format!("{secs}s"),
        _ => format!("{}m {:02}s", secs / 60, secs % 60),
    }
}

/// State shared between an activity and its spinner task.
struct Shared {
    message: String,
    /// The step under way, such as "pulling the image", shown after the
    /// message.
    step: std::sync::Mutex<String>,
    stopped: AtomicBool,
    done: AtomicU64,
    total: AtomicU64,
}

/// A running operation. On a terminal a spinner line shows the message, any
/// transfer progress and the elapsed time; elsewhere the message is printed
/// once. Dropping it (an error on the way) clears the line.
pub struct Activity {
    shared: Arc<Shared>,
    started: Instant,
    spinning: bool,
}

pub fn activity(message: impl Into<String>) -> Activity {
    let message = clean(&message.into());
    let spinning = capable(Stream::Err);
    let shared = Arc::new(Shared {
        message: message.clone(),
        step: std::sync::Mutex::default(),
        stopped: AtomicBool::new(false),
        done: AtomicU64::new(0),
        total: AtomicU64::new(0),
    });
    let started = Instant::now();
    if spinning {
        let shared = shared.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(90));
            for frame in FRAMES.iter().cycle() {
                tick.tick().await;
                let mut stderr = std::io::stderr().lock();
                if shared.stopped.load(Ordering::Acquire) {
                    return;
                }
                let line = spinner_line(&shared, frame, started.elapsed());
                let _ = write!(stderr, "\r\x1b[2K{line}");
                let _ = stderr.flush();
            }
        });
    } else {
        eprintln!("{message}...");
    }
    Activity { shared, started, spinning }
}

fn spinner_line(shared: &Shared, frame: &str, took: Duration) -> String {
    let message = &shared.message;
    let mut tail = Vec::new();
    let step = shared.step.lock().map(|s| s.clone()).unwrap_or_default();
    if !step.is_empty() {
        tail.push(step);
    }
    let total = shared.total.load(Ordering::Relaxed);
    let done = shared.done.load(Ordering::Relaxed);
    if total > 0 {
        let done = done.min(total);
        tail.push(format!("{} / {} ({}%)", bytes(done), bytes(total), done * 100 / total));
    } else if done > 0 {
        tail.push(bytes(done));
    }
    if done > 0 && took.as_secs_f64() > 0.5 {
        #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let rate = (done as f64 / took.as_secs_f64()) as u64;
        tail.push(format!("{}/s", bytes(rate)));
    }
    tail.push(elapsed(took));
    format!("{} {} {}", err(CYAN, frame), message, err(DIM, &format!("· {}", tail.join(" · "))))
}

impl Activity {
    /// Shows transfer progress against `total` bytes.
    pub fn track(&self, total: u64) {
        self.shared.total.store(total, Ordering::Relaxed);
    }

    /// A handle that counts bytes from another task.
    pub fn counter(&self) -> Counter {
        Counter(self.shared.clone())
    }

    /// Shows the step under way after the message; without a spinner,
    /// prints it on its own line.
    pub fn step(&self, text: &str) {
        let text = clean(text);
        if !self.spinning {
            eprintln!("  {text}...");
        }
        if let Ok(mut step) = self.shared.step.lock() {
            *step = text;
        }
    }

    /// Ends the line with `✓ text · elapsed`.
    pub fn done(self, text: &str) {
        let took = elapsed(self.started.elapsed());
        self.stop();
        eprintln!("{} {} {}", err(GREEN, "✓"), err(BOLD, &clean(text)), err(DIM, &format!("· {took}")));
    }

    /// Ends the line without a mark, for output that follows on stdout.
    pub fn clear(self) {
        self.stop();
    }

    fn stop(&self) {
        let mut stderr = std::io::stderr().lock();
        if !self.shared.stopped.swap(true, Ordering::AcqRel) && self.spinning {
            let _ = write!(stderr, "\r\x1b[2K");
            let _ = stderr.flush();
        }
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Counts bytes for an [`Activity`] from wherever the bytes move.
#[derive(Clone)]
pub struct Counter(Arc<Shared>);

impl Counter {
    pub fn advance(&self, n: u64) {
        self.0.done.fetch_add(n, Ordering::Relaxed);
    }
}

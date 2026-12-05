//! Terminal rendering: colors, the tunnel panel, request log lines, tables and
//! the connecting spinner. All UX lives here so the tunnel/setup/domain
//! commands stay readable.
//!
//! Color policy mirrors common CLI conventions: `NO_COLOR` disables,
//! `CLICOLOR_FORCE` (any value except `0`) forces colors even when stdout is a
//! pipe, otherwise colors only on a TTY. `CLICOLOR_FORCE=1 script -qc …` is how
//! the reconnect transcript is captured.

use std::io::IsTerminal;
use std::time::Duration;

use indicatif::{ProgressBar, ProgressDrawTarget};
use railgate_proto::RequestLog;

/// Whether stdout is an interactive terminal.
pub fn stdout_is_tty() -> bool {
    std::io::stdout().is_terminal()
}

/// Whether stderr is an interactive terminal (prompts/spinners).
pub fn stderr_is_tty() -> bool {
    std::io::stderr().is_terminal()
}

fn force_color() -> bool {
    match std::env::var("CLICOLOR_FORCE") {
        Ok(value) => value != "0",
        Err(_) => false,
    }
}

fn no_color() -> bool {
    std::env::var_os("NO_COLOR")
        .map(|value| !value.is_empty())
        .unwrap_or(false)
}

fn colors_enabled() -> bool {
    if force_color() {
        return true;
    }
    if no_color() {
        return false;
    }
    stdout_is_tty()
}

/// ANSI painter. Cheap to copy.
#[derive(Debug, Clone, Copy)]
pub struct Style {
    pub color: bool,
}

impl Style {
    pub fn auto() -> Self {
        Self {
            color: colors_enabled(),
        }
    }

    fn paint(self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }

    pub fn dim(self, text: &str) -> String {
        self.paint("2", text)
    }

    pub fn bold(self, text: &str) -> String {
        self.paint("1", text)
    }

    pub fn bold_green(self, text: &str) -> String {
        self.paint("1;32", text)
    }

    pub fn green(self, text: &str) -> String {
        self.paint("32", text)
    }

    pub fn yellow(self, text: &str) -> String {
        self.paint("33", text)
    }

    pub fn red(self, text: &str) -> String {
        self.paint("31", text)
    }

    pub fn cyan(self, text: &str) -> String {
        self.paint("36", text)
    }

    /// Color a 3-digit HTTP status: 5xx red, 4xx yellow, 3xx cyan, 2xx green.
    pub fn status(self, status: u16) -> String {
        let code = match status {
            500..=599 => "31",
            400..=499 => "33",
            300..=399 => "36",
            _ => "32",
        };
        self.paint(code, &status.to_string())
    }
}

/// Strip the SGR sequences we emit, for width calculations.
pub fn visible_len(text: &str) -> usize {
    let mut len = 0;
    let mut in_escape = false;
    for ch in text.chars() {
        if in_escape {
            if ch == 'm' {
                in_escape = false;
            }
        } else if ch == '\x1b' {
            in_escape = true;
        } else {
            len += 1;
        }
    }
    len
}

/// `HH:MM:SS` in the user's local timezone.
pub fn timestamp() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

/// Node CLI style: `12ms`, `1.2s`.
pub fn format_duration(ms: f64) -> String {
    if !ms.is_finite() || ms < 0.0 {
        return "0ms".to_owned();
    }
    if ms < 1000.0 {
        format!("{}ms", ms.round() as u64)
    } else {
        format!("{:.1}s", ms / 1000.0)
    }
}

/// Session summary duration: `1m 3s` / `42s`.
pub fn format_elapsed(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    let minutes = seconds / 60;
    let seconds = seconds % 60;
    if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

/// One request log line: `  12:00:00  200 GET /path  12ms`.
///
/// Writes to a caller-supplied buffered sink: request logs are the highest
/// frequency output and an unbuffered `println!` costs one write syscall per
/// proxied request.
pub fn write_request_log<W: std::io::Write>(
    out: &mut W,
    style: Style,
    log: &RequestLog,
    prefix: Option<&str>,
) -> std::io::Result<()> {
    let status = style.status(log.status);
    let duration = style.dim(&format_duration(log.duration_ms));
    let prefix = prefix
        .map(|name| format!("[{}] ", style.cyan(name)))
        .unwrap_or_default();
    writeln!(
        out,
        "  {}{}  {} {} {}  {}",
        prefix,
        style.dim(&timestamp()),
        status,
        log.method,
        log.path,
        duration
    )
}

/// Advisory notice: blank line, yellow `⚠`, blank line (Node parity).
pub fn print_notice(style: Style, message: &str) {
    println!();
    println!("  {}", style.yellow(&format!("⚠ {message}")));
    println!();
}

/// Non-fatal warning without surrounding blank lines.
pub fn print_warning(style: Style, message: &str) {
    println!("  {}", style.yellow(&format!("⚠ {message}")));
}

/// Success line.
pub fn print_success(style: Style, message: &str) {
    println!("  {}", style.green(&format!("✓ {message}")));
}

/// Dim informational line, no decoration.
pub fn print_info(style: Style, message: &str) {
    println!("  {}", style.dim(message));
}

/// Fatal error with optional hints, to stderr.
pub fn print_fatal(style: Style, message: &str, hints: &[String]) {
    eprintln!();
    eprintln!("  {}", style.red(&format!("✗ {message}")));
    for hint in hints {
        eprintln!("    {}", style.dim(hint));
    }
    eprintln!();
}

/// The boxed tunnel panel, matching the Node CLI's layout.
///
/// `lines` may contain ANSI color; widths use [`visible_len`]. `notes` are
/// printed dim below the box.
pub fn print_panel(style: Style, title: &str, lines: &[String], notes: &[String]) {
    let width = lines
        .iter()
        .map(|line| visible_len(line))
        .max()
        .unwrap_or(0)
        .max(title.len())
        + 4;

    println!();
    println!("  ┌{}┐", "─".repeat(width));
    let title_pad = width.saturating_sub(title.len() + 2);
    println!("  │ {}{} │", style.bold_green(title), " ".repeat(title_pad));
    println!("  │{}│", " ".repeat(width));
    for line in lines {
        let pad = width.saturating_sub(visible_len(line) + 2);
        println!("  │ {}{} │", line, " ".repeat(pad));
    }
    println!("  └{}┘", "─".repeat(width));
    for note in notes {
        println!("  {}", style.dim(note));
    }
    println!();
}

/// Connected HTTP/TCP URL choice for a registered tunnel.
///
/// The relay tells us whether `<name>.<base_domain>` is covered by its TLS
/// certificate. When it is not (e.g. Railway's `*.up.railway.app`), the path
/// URL is primary and the subdomain URL is a secondary "needs custom wildcard
/// domain" hint — exactly what the Node CLI does.
pub fn tunnel_urls(
    relay: &railgate_proto::RelayInfo,
    tunnel: &railgate_proto::RegisteredTunnel,
) -> (String, Option<String>, bool) {
    if tunnel.kind == "tcp" {
        if let Some(addr) = tunnel.tcp_addr.as_deref().filter(|a| !a.is_empty()) {
            return (format!("tcp://{addr}"), None, false);
        }
    }

    let subdomain = tunnel.url.clone().filter(|url| !url.is_empty());
    let path = tunnel.path_url.clone().filter(|url| !url.is_empty());

    if relay.wildcard_tls {
        let primary = subdomain
            .clone()
            .or_else(|| path.clone())
            .unwrap_or_default();
        let secondary = path.filter(|path| *path != primary);
        (primary, secondary, false)
    } else {
        let primary = path
            .clone()
            .or_else(|| subdomain.clone())
            .unwrap_or_default();
        let secondary = subdomain.filter(|url| *url != primary);
        let used_path = path.as_deref() == Some(primary.as_str());
        (primary, secondary, used_path)
    }
}

/// A simple aligned table. Cells may contain ANSI color.
pub fn print_table(style: Style, indent: usize, headers: &[&str], rows: &[Vec<String>]) {
    if rows.is_empty() {
        return;
    }
    let pad = " ".repeat(indent);
    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            if index < widths.len() {
                widths[index] = widths[index].max(visible_len(cell));
            }
        }
    }

    let mut header_line = String::new();
    for (index, header) in headers.iter().enumerate() {
        if index == headers.len() - 1 {
            header_line.push_str(header);
        } else {
            header_line.push_str(&format!("{:<width$}  ", header, width = widths[index]));
        }
    }
    println!("{pad}{}", style.dim(&header_line));
    for row in rows {
        let mut line = String::new();
        for (index, cell) in row.iter().enumerate() {
            if index == row.len().saturating_sub(1) {
                line.push_str(cell);
            } else {
                let padding = widths
                    .get(index)
                    .copied()
                    .unwrap_or(0)
                    .saturating_sub(visible_len(cell));
                line.push_str(cell);
                line.push_str(&" ".repeat(padding + 2));
            }
        }
        println!("{pad}{line}");
    }
}

/// Spinner that only renders on a TTY (indicatif hides itself otherwise, but
/// we also avoid emitting a stray line when piped).
pub struct Spinner {
    bar: Option<ProgressBar>,
    active: bool,
}

impl Spinner {
    pub fn new() -> Self {
        let bar = if stderr_is_tty() && stdout_is_tty() {
            let bar = ProgressBar::new_spinner();
            bar.set_draw_target(ProgressDrawTarget::stderr());
            Some(bar)
        } else {
            None
        };
        Self { bar, active: false }
    }

    pub fn is_tty(&self) -> bool {
        self.bar.is_some()
    }

    pub fn start(&mut self, message: &str) {
        if let Some(bar) = &self.bar {
            bar.set_message(message.to_owned());
            if !self.active {
                bar.enable_steady_tick(Duration::from_millis(80));
            }
            self.active = true;
        }
    }

    pub fn stop(&mut self) {
        if let Some(bar) = &self.bar {
            if self.active {
                bar.finish_and_clear();
            }
        }
        self.active = false;
    }
}

impl Default for Spinner {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use railgate_proto::{RegisteredTunnel, RelayInfo};

    fn relay(wildcard_tls: bool) -> RelayInfo {
        RelayInfo {
            version: "0.7.0".into(),
            base_domain: "relay.example.com".into(),
            protocol: "https".into(),
            wildcard_tls,
        }
    }

    fn http_tunnel() -> RegisteredTunnel {
        RegisteredTunnel {
            id: "web".into(),
            name: "web".into(),
            kind: "http".into(),
            url: Some("https://web.relay.example.com".into()),
            path_url: Some("https://relay.example.com/_t/web".into()),
            tcp_addr: None,
        }
    }

    #[test]
    fn path_url_is_primary_without_wildcard_tls() {
        let (primary, secondary, used_path) = tunnel_urls(&relay(false), &http_tunnel());
        assert_eq!(primary, "https://relay.example.com/_t/web");
        assert_eq!(secondary.as_deref(), Some("https://web.relay.example.com"));
        assert!(used_path);
    }

    #[test]
    fn subdomain_url_is_primary_with_wildcard_tls() {
        let (primary, secondary, used_path) = tunnel_urls(&relay(true), &http_tunnel());
        assert_eq!(primary, "https://web.relay.example.com");
        assert_eq!(
            secondary.as_deref(),
            Some("https://relay.example.com/_t/web")
        );
        assert!(!used_path);
    }

    #[test]
    fn tcp_tunnels_show_tcp_scheme() {
        let tunnel = RegisteredTunnel {
            id: "db".into(),
            name: "db".into(),
            kind: "tcp".into(),
            url: None,
            path_url: None,
            tcp_addr: Some("relay.example.com:20001".into()),
        };
        let (primary, secondary, used_path) = tunnel_urls(&relay(true), &tunnel);
        assert_eq!(primary, "tcp://relay.example.com:20001");
        assert!(secondary.is_none());
        assert!(!used_path);
    }

    #[test]
    fn durations_match_node_style() {
        assert_eq!(format_duration(0.4), "0ms");
        assert_eq!(format_duration(12.4), "12ms");
        assert_eq!(format_duration(999.6), "1000ms");
        assert_eq!(format_duration(1234.0), "1.2s");
        assert_eq!(format_elapsed(Duration::from_secs(63)), "1m 3s");
        assert_eq!(format_elapsed(Duration::from_secs(42)), "42s");
    }

    #[test]
    fn visible_length_ignores_ansi() {
        let style = Style { color: true };
        assert_eq!(visible_len(&style.green("hello")), 5);
        assert_eq!(visible_len("plain"), 5);
    }
}

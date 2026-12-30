/// How much trailing console output is kept to look for the prompt in, plenty
/// for a hostname and `login:` while bounding memory on chatty boots.
const WINDOW: usize = 1024;

const PROMPT: &str = "login:";

/// The tty the guest's serial getty runs on, its issue banner ends with this.
const BANNER_TTY: &str = "ttyS0";

/// Watches a guest serial console byte stream for the getty login prompt.
///
/// The prompt never ends in a newline and chunk boundaries are arbitrary so
/// this keeps a bounded window of the stream instead of reading line by line.
/// KubeVirt's console log container only emits whole lines though, so the
/// `login:` prompt itself usually never shows up. The issue banner agetty
/// prints just before it, ie `Ubuntu 24.04 LTS host ttyS0`, does, so that
/// counts too.
///
/// ```ignore
/// let mut seen = LoginDetector::default();
/// assert!(!seen.push(b"[  OK  ] Reached target Multi-User System.\r\n"));
/// assert!(!seen.push(b"test-vm lo"));
/// assert!(seen.push(b"gin: "));
/// ```
#[derive(Debug, Default)]
pub struct LoginDetector {
    window: Vec<u8>,
}

impl LoginDetector {
    /// Feed the next chunk of console output, true once a login prompt has
    /// been seen anywhere in the retained window.
    pub fn push(&mut self, chunk: &[u8]) -> bool {
        self.window.extend_from_slice(chunk);
        let excess = self.window.len().saturating_sub(WINDOW);
        self.window.drain(..excess);

        let text = String::from_utf8_lossy(&self.window);
        strip_ansi(&text)
            .split(['\r', '\n'])
            .any(|line| is_login_line(line.trim()))
    }
}

fn is_login_line(line: &str) -> bool {
    line.ends_with(PROMPT) || is_issue_banner(line)
}

/// An agetty issue banner, a line of words whose last one is the serial tty.
/// Systemd status lines and kernel messages that merely mention the tty are
/// bracketed or talk about getty, those aren't a login being offered.
fn is_issue_banner(line: &str) -> bool {
    let mut words = line.split_whitespace();
    let last = words
        .next_back()
        .map(|word| word.trim_matches(['(', ')', '.']));
    last == Some(BANNER_TTY)
        && words.next().is_some()
        && !line.starts_with('[')
        && !line.to_ascii_lowercase().contains("getty")
}

/// The console text with escape sequences removed, for showing what the guest
/// is printing.
pub fn printable(chunk: &[u8]) -> String {
    strip_ansi(&String::from_utf8_lossy(chunk))
}

/// Drop terminal escape sequences, serial consoles are full of color and
/// cursor movement that would otherwise hide the prompt.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        // CSI is ESC [ params, ended by a byte in @..~. Anything else after
        // ESC is a two byte sequence.
        if chars.next_if_eq(&'[').is_some() {
            chars
                .by_ref()
                .find(|terminator| ('@'..='~').contains(terminator));
        } else {
            chars.next();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_the_issue_banner_that_is_logged_instead_of_the_prompt() {
        let mut seen = LoginDetector::default();
        assert!(!seen.push(b"[  OK  ] Reached target multi-user.target.\r\n"));
        assert!(seen.push(b"\r\nUbuntu 24.04.2 LTS hvm-6b2ee78a-000 ttyS0\r\n\r\n"));
    }

    #[test]
    fn detects_a_banner_ending_in_the_tty_in_parentheses() {
        assert!(LoginDetector::default().push(b"Welcome to SUSE Linux - Kernel 6.4 (ttyS0).\r\n"));
    }

    #[test]
    fn ignores_lines_that_only_mention_the_serial_tty() {
        let mut seen = LoginDetector::default();
        assert!(!seen.push(b"[    0.000000] Command line: ro console=tty1 console=ttyS0\r\n"));
        assert!(!seen.push(b"[    0.9] printk: legacy console [ttyS0] enabled\r\n"));
        assert!(
            !seen.push(b"[  OK  ] Started serial-getty@ttyS0.service - Serial Getty on ttyS0.\r\n")
        );
        assert!(!seen.push(b"Started Serial Getty on ttyS0\r\n"));
        assert!(!seen.push(b"ttyS0\r\n"));
        assert!(!seen.push(b"Ubuntu 24.04.2 LTS hvm tty1\r\n"));
    }

    #[test]
    fn printable_drops_escape_sequences() {
        assert_eq!(printable(b"\x1b[1mhello\x1b[0m\r\n"), "hello\r\n");
    }

    #[test]
    fn detects_a_plain_prompt() {
        assert!(LoginDetector::default().push(b"test-vm login: "));
    }

    #[test]
    fn detects_a_prompt_split_across_chunks() {
        let mut seen = LoginDetector::default();
        assert!(!seen.push(b"[  OK  ] Reached target multi-user.target.\r\n\r\ntest-vm lo"));
        assert!(seen.push(b"gin: "));
    }

    #[test]
    fn detects_a_prompt_wrapped_in_escape_sequences() {
        assert!(LoginDetector::default().push(b"\x1b[1mtest-vm login:\x1b[0m \x1b[?25h"));
    }

    #[test]
    fn detects_a_prompt_followed_by_more_output() {
        let mut seen = LoginDetector::default();
        assert!(seen.push(b"test-vm login: \r\ncloud-init[512]: Cloud-init finished\r\n"));
    }

    #[test]
    fn ignores_boot_noise_and_motd_mentions() {
        let mut seen = LoginDetector::default();
        assert!(!seen.push(b"[    0.000000] Linux version 6.8.0\r\n"));
        assert!(!seen.push(b"[  OK  ] Started Getty on tty1.\r\n"));
        assert!(!seen.push(b"Last login: Mon Jan  1 00:00:00 2024 from 10.0.0.1\r\n"));
        assert!(!seen.push(b"login: is needed to continue\r\n"));
    }

    #[test]
    fn survives_a_window_cut_through_a_multibyte_char() {
        let mut seen = LoginDetector::default();
        let noise = "é".repeat(WINDOW);
        assert!(!seen.push(noise.as_bytes()));
        assert!(seen.push(b"\r\ntest-vm login: "));
    }
}

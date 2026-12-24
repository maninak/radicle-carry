//! Terminal styling, hand-rolled ANSI that shows on a terminal only.
//!
//! `run`, `state::log` and the log file never use it, so the journal and the file stay plain.

use std::env;
use std::ffi::OsStr;
use std::io::{self, IsTerminal as _};

use radicle::node::NodeId;

/// How one output stream is dressed: colour on a terminal that wants it, plain otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    uses_colour: bool,
}

/// Whether a stream gets colour. `NO_COLOR` set to anything but the empty string turns it off,
/// as no-color.org says, and so does `TERM=dumb`.
fn is_colour_wanted(is_terminal: bool, no_color: Option<&OsStr>, term: Option<&OsStr>) -> bool {
    is_terminal
        && no_color.is_none_or(OsStr::is_empty)
        && term.is_none_or(|term| term != OsStr::new("dumb"))
}

/// Whether the terminal reads colour codes. Windows' own console does once it is told to, and
/// a terminal that sets `TERM`, as Git Bash does, always does.
#[cfg(windows)]
fn shows_colour(term: Option<&OsStr>) -> bool {
    anstyle_query::windows::enable_ansi_colors() == Some(true) || term.is_some()
}

#[cfg(not(windows))]
fn shows_colour(_: Option<&OsStr>) -> bool {
    true
}

impl Style {
    /// No colour, for tests that compare text.
    pub const PLAIN: Style = Style { uses_colour: false };

    /// Colour on, for the README's example output, which `docs/make-examples.sh` draws.
    #[cfg(test)]
    pub const COLOUR: Style = Style { uses_colour: true };

    /// The style for what goes to stdout.
    pub fn for_stdout_from_env() -> Self {
        Self::from_env(io::stdout().is_terminal())
    }

    /// The style for what goes to stderr.
    pub fn for_stderr_from_env() -> Self {
        Self::from_env(io::stderr().is_terminal())
    }

    fn from_env(is_terminal: bool) -> Self {
        let no_color = env::var_os("NO_COLOR");
        let term = env::var_os("TERM");
        let is_terminal = is_terminal && shows_colour(term.as_deref());
        Self {
            uses_colour: is_colour_wanted(is_terminal, no_color.as_deref(), term.as_deref()),
        }
    }

    fn paint(self, code: &str, text: &str) -> String {
        if self.uses_colour {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }

    pub fn bold(self, text: &str) -> String {
        self.paint("1", text)
    }

    pub fn dim(self, text: &str) -> String {
        self.paint("2", text)
    }

    /// A command the user can copy.
    pub fn command(self, text: &str) -> String {
        self.paint("36", text)
    }

    /// A finished thing, or one that is fine.
    pub fn ok_mark(self) -> String {
        self.paint("32", "✓")
    }

    /// A thing that went wrong or stands in the way.
    pub fn fail_mark(self) -> String {
        self.paint("31", "✗")
    }

    /// A thing the user should look at, though nothing is broken.
    pub fn warn_mark(self) -> String {
        self.paint("33", "!")
    }

    /// A neutral item.
    pub fn dot_mark(self) -> String {
        self.paint("2", "·")
    }
}

/// `text` as a sentence: its first letter capital and a full stop at the end unless it
/// already ends in one, so a joined clause never reads `auth., next try`. A Node ID it starts with
/// is left as it is, because a capital makes it another ID.
pub fn sentence(text: &str) -> String {
    let text = text.trim();
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let is_nid = text
        .split_whitespace()
        .next()
        .is_some_and(|word| word.parse::<NodeId>().is_ok());
    let mut text = if is_nid {
        text.to_owned()
    } else {
        first.to_uppercase().chain(chars).collect()
    };
    if !text.ends_with(['.', '!', '?']) {
        text.push('.');
    }
    text
}

/// `text` without its surrounding spaces and the full stops at its end, so it can be joined.
pub fn clause(text: &str) -> &str {
    text.trim().trim_end_matches('.')
}

/// How long ago `secs` is from `now`, in the largest whole unit, for `added 3 days ago`.
pub fn ago(secs: u64, now: u64) -> String {
    let elapsed = now.saturating_sub(secs);
    let (count, unit) = match elapsed {
        0..60 => return "just now".to_owned(),
        60..3_600 => (elapsed / 60, "minute"),
        3_600..86_400 => (elapsed / 3_600, "hour"),
        86_400..1_209_600 => (elapsed / 86_400, "day"),
        1_209_600..5_184_000 => (elapsed / 604_800, "week"),
        _ => (elapsed / 2_592_000, "month"),
    };
    format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" })
}

/// The width `text` takes on screen, counting characters, which is right for the names and
/// titles rad carry pads.
pub fn width(text: &str) -> usize {
    text.chars().count()
}

/// `text` padded with spaces on the right to `to` characters.
pub fn pad(text: &str, to: usize) -> String {
    let gap = to.saturating_sub(width(text));
    format!("{text}{}", " ".repeat(gap))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_needs_a_terminal_an_unset_or_empty_no_color_and_a_term_that_is_not_dumb() {
        let off = |no_color: Option<&str>, term: Option<&str>, is_terminal: bool| {
            !is_colour_wanted(is_terminal, no_color.map(OsStr::new), term.map(OsStr::new))
        };
        assert!(!off(None, Some("xterm-256color"), true));
        assert!(!off(Some(""), None, true));
        assert!(off(Some("1"), Some("xterm"), true));
        assert!(off(None, Some("dumb"), true));
        assert!(off(None, Some("xterm"), false));
    }

    #[test]
    fn plain_style_prints_the_bare_text_and_colour_wraps_it() {
        assert_eq!(Style::PLAIN.ok_mark(), "✓");
        let coloured = Style { uses_colour: true };
        assert_eq!(coloured.fail_mark(), "\x1b[31m✗\x1b[0m");
    }

    #[test]
    fn a_sentence_never_gets_a_second_full_stop() {
        assert_eq!(
            sentence("your Radicle CLI's private key cannot sign yet. Run rad auth."),
            "Your Radicle CLI's private key cannot sign yet. Run rad auth."
        );
        assert_eq!(
            sentence("the commit has not arrived yet"),
            "The commit has not arrived yet."
        );
        assert_eq!(clause("Run rad auth."), "Run rad auth");
    }

    /// A user copies the ID into the next command.
    #[test]
    fn a_sentence_that_starts_with_a_node_id_keeps_the_id() {
        let nid = "z6MktKPgBZH4ho7Qs6izgcoHTtsLScDcArYtQU6k2gbvD486";
        assert_eq!(
            sentence(&format!("{nid} is down")),
            format!("{nid} is down.")
        );
    }

    #[test]
    fn an_age_reads_in_the_largest_whole_unit() {
        assert_eq!(ago(1_000, 1_030), "just now");
        assert_eq!(ago(0, 3_600), "1 hour ago");
        assert_eq!(ago(0, 3 * 86_400), "3 days ago");
        assert_eq!(ago(0, 15 * 86_400), "2 weeks ago");
        assert_eq!(ago(500, 100), "just now");
    }
}

//! How an agent says its delegated task ended when it cannot call
//! `tasks.complete`: a [`DONE_MARKER`] or [`BLOCKED_MARKER`] line in its last
//! message (`service::turn_end`), and a task's title.
//!
//! The goal goes to the agent alone; how to say it finished is declared once,
//! not in the conversation: the MCP server's `instructions` and the
//! `tasks.complete` tool's description. Either the call or the marker is the
//! signal; an agent with neither ends `idle_unconfirmed` for the device to
//! confirm.

use super::domain::one_line;
use super::service::SUMMARY_CHARS;

/// The line an agent prints when the delegated goal is finished.
pub(crate) const DONE_MARKER: &str = "MUQUN_TASK_DONE:";
/// The line it prints when it stopped because it needs the user.
pub(crate) const BLOCKED_MARKER: &str = "MUQUN_TASK_BLOCKED:";
pub(crate) const SUMMARY_PLACEHOLDER: &str = "<one-line summary>";
pub(crate) const REASON_PLACEHOLDER: &str = "<one-line reason>";
/// Words of the completion request older gateways sent that can only come
/// from its echo; a marker counts only below the last line holding one.
/// Several, since a narrow display wraps the echo anywhere.
const ECHO_WORDS: [&str; 6] = [
    "exactly in this form",
    "<one-line",
    "one-line summary>",
    "summary>",
    "one-line reason>",
    "reason>",
];
/// The source of a move to `waiting` on a blocked marker.
pub(crate) const MARKER_BLOCKED: &str = "marker_blocked";
/// A task's title is cut to this many characters...
const TITLE_CHARS: usize = 60;
/// ... back to a word when that keeps at least this many.
const MIN_TITLE_CUT: usize = 30;

/// The opening of the completion instruction this gateway once sent with
/// a delegated goal (every wording began with it). Goals now go alone -- the
/// agent learns how to finish from the MCP server's instructions and the
/// `tasks.complete` tool -- but sessions from before still hold it, and the
/// served transcript cuts it ([`super::transcript`]).
pub(crate) const REQUEST_OPENING: &str = "When the whole task is finished, ";

/// The last wording of that instruction, for the tests of what reads it.
#[cfg(test)]
pub(crate) const LAST_REQUEST: &str = "When the whole task is finished, call the muqun tool \
    tasks.complete with a one-line summary, or with outcome \"blocked\" and the reason if you \
    stopped because you need the user (a missing file, an unclear request, a permission you \
    cannot get); if you cannot call it, print one line exactly in this form: \
    MUQUN_TASK_DONE: <one-line summary> -- or, blocked, MUQUN_TASK_BLOCKED: <one-line reason>";

/// How an agent said its task ended, with its one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Marker {
    Done(String),
    /// `count`: how many lines in the output read as this very marker, so
    /// the same reason printed again (after the user answered) is new.
    Blocked {
        reason: String,
        count: usize,
    },
}

/// The last marker in `output`, done or blocked, read as [`marker_line`]
/// reads one, below any echoed completion request. Code fences are not
/// looked at: a window of output can start inside one.
pub(crate) fn marker(output: &str) -> Option<Marker> {
    let found = marker_lines(output);
    match &found.last()?.2 {
        Marker::Blocked { reason, .. } => {
            let same = |(_, _, m): &&(usize, usize, Marker)| matches!(m, Marker::Blocked { reason: r, .. } if r == reason);
            Some(Marker::Blocked {
                reason: reason.clone(),
                count: found.iter().filter(same).count(),
            })
        }
        done => Some(done.clone()),
    }
}

/// Where in `output` [`marker`] reads the task's end from: the index of
/// the line in `output.lines()` and the byte where the marker starts in it
/// (the marker runs to the line's end). The one span the served transcript
/// leaves out ([`super::transcript`]), so a marker the ledger ignores stays
/// in view.
pub(crate) fn consumed_marker(output: &str) -> Option<(usize, usize)> {
    marker_lines(output)
        .last()
        .map(|(line, start, _)| (*line, *start))
}

/// Every marker that counts in `output`: its line, where it starts on it,
/// and what it says, below the last line holding the completion
/// instruction older gateways sent.
fn marker_lines(output: &str) -> Vec<(usize, usize, Marker)> {
    let lines: Vec<&str> = output.lines().collect();
    let below_echo = lines
        .iter()
        .rposition(|line| ECHO_WORDS.iter().any(|word| line.contains(word)))
        .map_or(0, |echo| echo + 1);
    lines
        .iter()
        .enumerate()
        .skip(below_echo)
        .filter_map(|(at, line)| {
            let (start, marker) = marker_line(line)?;
            Some((at, start, marker))
        })
        .collect()
}

/// Whether `line` opens or closes a markdown code fence (for display:
/// detection does not look at fences).
pub(crate) fn is_fence(line: &str) -> bool {
    let line = line.trim();
    line.starts_with("```") || line.starts_with("~~~")
}

/// The first marker on `line` that counts, and the byte it starts at: one
/// at the line's start (after any bullet or markup the agent draws) or
/// right after the agent's own words on it ("Done.MUQUN_TASK_DONE: …"), but
/// not inside a word, nor quoted mid-sentence (after a backtick or quote),
/// and with a line that is not a placeholder or a piece of one. The marker
/// runs to the line's end; what follows it is the summary or reason.
fn marker_line(line: &str) -> Option<(usize, Marker)> {
    let mut found: Vec<(usize, bool)> = [(DONE_MARKER, true), (BLOCKED_MARKER, false)]
        .iter()
        .flat_map(|(token, done)| line.match_indices(token).map(move |(at, _)| (at, *done)))
        .filter(|(at, _)| {
            let before = &line[..*at];
            let at_start = !before.chars().any(char::is_alphanumeric);
            let previous = before.chars().next_back();
            // ASCII only: text in a script without spaces runs into the
            // marker ("已完成MUQUN_TASK_DONE: …") and still counts.
            let in_word = previous.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            let quoted = previous.is_some_and(|c| matches!(c, '`' | '"' | '\'' | '“' | '‘'));
            at_start || !(in_word || quoted)
        })
        .collect();
    found.sort_unstable();
    found.into_iter().find_map(|(at, done)| {
        let (token, placeholder) = if done {
            (DONE_MARKER, SUMMARY_PLACEHOLDER)
        } else {
            (BLOCKED_MARKER, REASON_PLACEHOLDER)
        };
        let mut text = line[at + token.len()..].trim();
        // Markup that opened the marker (`` ` ``, `**`) closes it, not the summary.
        let opener: String = line[..at]
            .chars()
            .rev()
            .take_while(|c| matches!(c, '`' | '*' | '"' | '_'))
            .collect();
        if !opener.is_empty() {
            text = text.trim_end_matches(|c| opener.contains(c)).trim_end();
        }
        let stand_in = text.starts_with('<')
            || placeholder.starts_with(text)
            || text.trim_matches(|c| c == '.' || c == '…').is_empty();
        if stand_in {
            return None;
        }
        let text = one_line(text, SUMMARY_CHARS);
        Some((
            at,
            if done {
                Marker::Done(text)
            } else {
                Marker::Blocked {
                    reason: text,
                    count: 1,
                }
            },
        ))
    })
}

/// A task's title: its label, else the first sentence of the name its agent
/// session gave itself, else its goal's first sentence ([`first_sentence`])
/// -- cut to [`TITLE_CHARS`] with `…`, back to a word when that keeps
/// [`MIN_TITLE_CUT`] characters.
pub(crate) fn title(label: Option<&str>, session_title: Option<&str>, goal: &str) -> String {
    let text = match (label, session_title) {
        (Some(label), _) => label,
        (None, Some(name)) => first_sentence(name),
        (None, None) => first_sentence(goal),
    };
    let text = one_line(text, usize::MAX);
    let line = one_line(&text, TITLE_CHARS);
    let Some(cut) = line.strip_suffix('…') else {
        return line;
    };
    // Cut mid-word unless a space came next: back to the last whole word,
    // when that keeps at least MIN_TITLE_CUT characters; else a hard cut.
    let whole = text[cut.len()..].starts_with(' ');
    match cut.rsplit_once(' ') {
        Some((words, _)) if !whole && words.chars().count() >= MIN_TITLE_CUT => {
            format!("{words}…")
        }
        _ => line,
    }
}

/// `text` up to the first `.` or `?`/`!` followed by a space or the end
/// (`.` itself left out; a `.` inside a word, as in `main.rs`, does not end
/// it, but one running a sentence into the next, as in `done.Next`, does),
/// a `。`/`？`/`！`, or a line end. A text that starts with a stop has
/// its first line instead, so a title is never empty.
fn first_sentence(text: &str) -> &str {
    let text = text.trim();
    let sentence = sentence_of(text);
    if sentence
        .trim_matches(|c: char| c.is_whitespace() || c.is_ascii_punctuation() || c == '…')
        .is_empty()
    {
        return text.lines().next().unwrap_or(text);
    }
    sentence
}

fn sentence_of(text: &str) -> &str {
    let mut chars = text.char_indices().peekable();
    let mut before = ' ';
    while let Some((at, c)) = chars.next() {
        let next = chars.peek().map(|(_, next)| *next);
        let spaced = next.is_none_or(char::is_whitespace);
        // `exists.File`: a sentence run into the next one.
        let run_on = before.is_lowercase() && next.is_some_and(char::is_uppercase);
        before = c;
        let cut = match c {
            '\n' | '。' | '.' if c != '.' || spaced || run_on => Some(at),
            '？' | '！' => Some(at + c.len_utf8()),
            '?' | '!' if spaced => Some(at + c.len_utf8()),
            _ => None,
        };
        if let Some(cut) = cut {
            return &text[..cut];
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marker_is_read_off_the_agent_s_own_line() {
        // The request echoed in the prompt is not the marker; the agent's line is.
        let goal = format!("fix the build\n\n{LAST_REQUEST}");
        let echoed = format!("> {}\n", goal.replace('\n', "\n  "));
        assert_eq!(marker(&echoed), None);
        let finished = format!("{echoed}⏺ MUQUN_TASK_DONE: build fixed,   12 tests pass\n\n❯ \n");
        assert_eq!(
            marker(&finished),
            Some(Marker::Done("build fixed, 12 tests pass".into()))
        );
        let blocked = format!("{echoed}⏺ MUQUN_TASK_BLOCKED: notes.md does not exist\n");
        assert_eq!(
            marker(&blocked),
            Some(Marker::Blocked {
                reason: "notes.md does not exist".into(),
                count: 1
            })
        );
        // A marker after the agent's own words on the same line counts; one
        // inside a word or quoted does not.
        assert_eq!(
            marker("Hello. How can I help?MUQUN_TASK_DONE: Greeted the user"),
            Some(Marker::Done("Greeted the user".into()))
        );
        for mention in [
            "XMUQUN_TASK_DONE: no",
            "I print `MUQUN_TASK_DONE: x` at the end",
            "the line \"MUQUN_TASK_BLOCKED: why\" is for later",
        ] {
            assert_eq!(marker(mention), None, "{mention}");
        }
        assert_eq!(
            marker("`MUQUN_TASK_DONE: fixed`"),
            Some(Marker::Done("fixed".into()))
        );
        // CJK runs into the marker without a space and still counts.
        assert_eq!(
            marker("已完成MUQUN_TASK_DONE: 文档已更新"),
            Some(Marker::Done("文档已更新".into()))
        );
        // A window of output that starts inside a code fence still finds
        // the agent's marker after the fence closes.
        let mid_fence = "  let x = 1;\n```\n\u{23fa} MUQUN_TASK_DONE: built\n";
        assert_eq!(marker(mid_fence), Some(Marker::Done("built".into())));
        // An agent restating the request writes a placeholder of its own.
        for not_yet in [
            "> When the whole task is finished, print one line exactly in this form:\n  MUQUN_TASK_DONE: <one-line\n  summary>\n",
            "⏺ I will end with\n  MUQUN_TASK_DONE: <summary>\n",
            "⏺ I will end with\n  MUQUN_TASK_DONE: …\n",
            "⏺ Otherwise\n  MUQUN_TASK_BLOCKED: <one-\n",
        ] {
            assert_eq!(marker(not_yet), None, "{not_yet}");
        }
    }

    #[test]
    fn a_title_is_the_label_the_session_name_or_the_goal_s_first_sentence() {
        let long = "fix the build ".repeat(9);
        for (label, session, goal, expected) in [
            (Some("build"), Some("Fix CI"), "fix the build", "build"),
            (None, Some("Fix CI"), "fix the build", "Fix CI"),
            (
                None,
                Some("Creating the requested file and verifying it exists.File creation…"),
                "make a file",
                "Creating the requested file and verifying it exists",
            ),
            (None, None, ". fix it", ". fix it"),
            (
                None,
                None,
                "In /very/long/path/to/some/deeply/nested/project/directory/of/the/app run the tests",
                "In /very/long/path/to/some/deeply/nested/project/directory/…",
            ),
            (
                None,
                None,
                "Fix src/main.rs. Then run the tests",
                "Fix src/main.rs",
            ),
            (
                None,
                None,
                "Why does it fail? Look at the log",
                "Why does it fail?",
            ),
            (None, None, "整理笔记。然后提交", "整理笔记"),
            (None, None, "first line\nsecond line", "first line"),
            (
                None,
                None,
                long.as_str(),
                "fix the build fix the build fix the build fix the build fix…",
            ),
        ] {
            assert_eq!(title(label, session, goal), expected, "{goal}");
        }
    }
}

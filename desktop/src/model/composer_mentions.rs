//! Mention tokens in a composer draft — App `lib/composer-mentions.ts`.
//!
//! Computers are `@name`; files are the inserted path. Ranges drive atomic
//! backspace for typed mentions that are not yet pills, and computer mention
//! extraction resolves `@name` references to immutable `computer_ids`.

use crate::hub::PeerMention;

/// Maximum distinct computers one prompt/task may reference (App `MAX_TASK_MENTIONS`).
pub const MAX_TASK_MENTIONS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MentionKind {
    Computer,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionToken {
    pub text: String,
    pub kind: MentionKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MentionRange {
    pub start: usize,
    pub end: usize,
    pub kind: MentionKind,
}

fn stands_alone(text: &str, start: usize, end: usize) -> bool {
    let before_ok = start == 0
        || text[..start]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_whitespace());
    let after_ok = end >= text.len()
        || text[end..]
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace());
    before_ok && after_ok
}

/// Every standing occurrence of a token; longest wins overlaps; sorted.
pub fn mention_ranges(text: &str, tokens: &[MentionToken]) -> Vec<MentionRange> {
    if text.is_empty() || tokens.is_empty() {
        return Vec::new();
    }
    let mut by_length: Vec<&MentionToken> = tokens.iter().filter(|t| !t.text.is_empty()).collect();
    by_length.sort_by_key(|t| std::cmp::Reverse(t.text.len()));
    let mut seen = std::collections::HashSet::new();
    by_length.retain(|t| seen.insert(t.text.as_str()));

    let mut taken: Vec<MentionRange> = Vec::new();
    for token in by_length {
        let mut from = 0;
        while let Some(rel) = text[from..].find(&token.text) {
            let start = from + rel;
            let end = start + token.text.len();
            let step = text[start..].chars().next().map_or(1, char::len_utf8);
            from = start + step;
            if !stands_alone(text, start, end) {
                continue;
            }
            if taken
                .iter()
                .any(|range| start < range.end && end > range.start)
            {
                continue;
            }
            taken.push(MentionRange {
                start,
                end,
                kind: token.kind,
            });
        }
    }
    taken.sort_by_key(|r| r.start);
    taken
}

/// Backspace at the end of a mention removes the whole token (App rule).
pub fn delete_mention_atomically(
    prev: &str,
    next: &str,
    ranges: &[MentionRange],
    caret: usize,
) -> Option<(String, usize)> {
    if ranges.is_empty() || caret == 0 || !prev.is_char_boundary(caret) {
        return None;
    }
    let range = *ranges.iter().find(|r| r.end == caret)?;
    let removed = prev[..caret].chars().next_back()?;
    let cut = caret - removed.len_utf8();
    let mut one_removed = String::with_capacity(prev.len() - removed.len_utf8());
    one_removed.push_str(&prev[..cut]);
    one_removed.push_str(&prev[caret..]);
    if one_removed != next {
        return None;
    }
    let mut text = String::with_capacity(prev.len() - (range.end - range.start));
    text.push_str(&prev[..range.start]);
    text.push_str(&prev[range.end..]);
    Some((text, range.start))
}

/// Unique computer names mentioned as standing `@name` tokens in `text`, in order
/// of appearance (App `mentionedComputers`).
pub fn mentioned_computers(text: &str, names: &[impl AsRef<str>]) -> Vec<String> {
    let tokens: Vec<MentionToken> = names
        .iter()
        .filter(|n| !n.as_ref().is_empty())
        .map(|n| MentionToken {
            text: format!("@{}", n.as_ref()),
            kind: MentionKind::Computer,
        })
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for range in mention_ranges(text, &tokens) {
        let name = text[range.start..range.end].trim_start_matches('@');
        if seen.insert(name.to_string()) {
            out.push(name.to_string());
        }
    }
    out
}

/// Resolve standing `@name` computer mentions in `text` against `offered` peers
/// into immutable `computer_ids` (App `mentionsIn` / `taskMentions`).
///
/// Returns `Ok(vec![])` when `text` names no offered computer. Returns `Err`
/// when a named computer is unreachable/revoked, ambiguous, exceeds
/// [`MAX_TASK_MENTIONS`], or lacks an immutable gateway server id.
pub fn resolve_computer_ids(text: &str, offered: &[PeerMention]) -> Result<Vec<String>, String> {
    let names: Vec<&str> = offered.iter().map(|p| p.name.as_str()).collect();
    let named = mentioned_computers(text, &names);
    if named.is_empty() {
        return Ok(Vec::new());
    }
    if named.len() > MAX_TASK_MENTIONS {
        return Err(format!(
            "At most {MAX_TASK_MENTIONS} computers can be referenced in one message."
        ));
    }
    let mut ids = Vec::with_capacity(named.len());
    let mut seen_ids = std::collections::HashSet::new();
    for name in named {
        let lower = name.to_lowercase();
        let matches: Vec<&PeerMention> = offered
            .iter()
            .filter(|p| p.name.to_lowercase() == lower)
            .collect();
        if matches.len() != 1 {
            return Err(format!("Computer @{name} is ambiguous or unavailable."));
        }
        let peer = matches[0];
        if peer.revoked || !peer.reachable {
            return Err(format!("Computer @{name} is unavailable."));
        }
        if let Some(wire_id) = peer.wire_server_id() {
            if seen_ids.insert(wire_id.to_string()) {
                ids.push(wire_id.to_string());
            }
        } else if !matches!(peer.server_id.as_str(), "self" | "local") {
            return Err(format!("Computer @{name} is unavailable."));
        }
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(id: &str, name: &str, reachable: bool, revoked: bool, current: bool) -> PeerMention {
        PeerMention {
            server_id: id.into(),
            name: name.into(),
            reachable,
            revoked,
            current,
            url: None,
            machine_id: None,
        }
    }

    #[test]
    fn ranges_find_computers_and_files() {
        let tokens = [
            MentionToken {
                text: "@mini".into(),
                kind: MentionKind::Computer,
            },
            MentionToken {
                text: "src/main.rs".into(),
                kind: MentionKind::File,
            },
        ];
        let ranges = mention_ranges("see @mini and src/main.rs please", &tokens);
        assert_eq!(ranges.len(), 2);
        assert_eq!(ranges[0].kind, MentionKind::Computer);
        assert_eq!(ranges[1].kind, MentionKind::File);
    }

    #[test]
    fn utf8_file_and_computer_mentions_never_panic() {
        let tokens = [
            MentionToken {
                text: "@迷你主机".into(),
                kind: MentionKind::Computer,
            },
            MentionToken {
                text: "文档/设计.md".into(),
                kind: MentionKind::File,
            },
        ];
        let text = "查看 文档/设计.md 和 @迷你主机 再看 文档/设计.md";
        let ranges = mention_ranges(text, &tokens);
        assert_eq!(ranges.len(), 3);
        assert_eq!(&text[ranges[0].start..ranges[0].end], "文档/设计.md");
        assert_eq!(&text[ranges[1].start..ranges[1].end], "@迷你主机");
        assert_eq!(&text[ranges[2].start..ranges[2].end], "文档/设计.md");
    }

    #[test]
    fn resolve_computer_ids_checks_reachability_ambiguity_and_cap() {
        let offered = vec![
            PeerMention {
                server_id: "self".into(),
                name: "studio".into(),
                reachable: true,
                revoked: false,
                current: true,
                url: None,
                machine_id: Some("srv-studio".into()),
            },
            peer("srv-mini", "mini", true, false, false),
            peer("srv-off", "offline-box", false, false, false),
            peer("srv-rev", "revoked-box", false, true, false),
        ];
        assert_eq!(
            resolve_computer_ids("check @studio and @mini", &offered).unwrap(),
            vec!["srv-studio", "srv-mini"]
        );
        assert!(resolve_computer_ids("read @src/mini.ts", &offered)
            .unwrap()
            .is_empty());
        assert!(resolve_computer_ids("run on @offline-box", &offered).is_err());
        assert!(resolve_computer_ids("run on @revoked-box", &offered).is_err());

        let dup = vec![
            peer("srv-1", "mini", true, false, false),
            peer("srv-2", "MINI", true, false, false),
        ];
        assert!(resolve_computer_ids("run on @mini", &dup).is_err());

        let nine: Vec<PeerMention> = (1..=9)
            .map(|i| peer(&format!("srv-{i}"), &format!("c{i}"), true, false, false))
            .collect();
        let prompt = (1..=9)
            .map(|i| format!("@c{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(resolve_computer_ids(&prompt, &nine).is_err());
    }

    #[test]
    fn atomic_backspace_eats_whole_mention() {
        let prev = "hi @mini";
        let caret = 8;
        let next = "hi @min";
        let ranges = mention_ranges(
            prev,
            &[MentionToken {
                text: "@mini".into(),
                kind: MentionKind::Computer,
            }],
        );
        assert_eq!(
            ranges,
            [MentionRange {
                start: 3,
                end: 8,
                kind: MentionKind::Computer
            }]
        );
        let (text, at) = delete_mention_atomically(prev, next, &ranges, caret).unwrap();
        assert_eq!(text, "hi ");
        assert_eq!(at, 3);
    }

    #[test]
    fn email_is_not_a_mention() {
        let ranges = mention_ranges(
            "a@b.com",
            &[MentionToken {
                text: "@b".into(),
                kind: MentionKind::Computer,
            }],
        );
        assert!(ranges.is_empty());
    }
}

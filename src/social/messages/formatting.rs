//! The plain text of a formatted message, for quotes, alerts, and the conversations list, which show no
//! formatting. Formatted messages use the small Markdown subset that
//! the client writes in `src/lib/message-format.ts`: a backslash escapes a marker. The two must agree.

/// Previews show far less than this. Reading more would let one long message of unfinished markers cost much time.
const PREVIEW_SOURCE_CHARS: usize = 2000;

/// The start of the message as plain text, long enough for any preview: without markers when it is formatted, and
/// unchanged when it is not.
pub(crate) fn plain_text(content: &str, formatted: bool) -> String {
    if !formatted {
        return content.to_string();
    }
    let content = content
        .char_indices()
        .nth(PREVIEW_SOURCE_CHARS)
        .map_or(content, |(end, _)| &content[..end]);
    let mut lines = Vec::new();
    let mut fence: Option<usize> = None;
    for line in content.lines() {
        let backticks = line
            .chars()
            .take_while(|character| *character == '`')
            .count();
        match fence {
            Some(opening) if backticks >= opening && line.trim_end().len() == backticks => {
                fence = None;
            }
            // Code keeps every character.
            Some(_) => lines.push(line.to_string()),
            None if backticks >= 3 => fence = Some(backticks),
            None => lines.push(inline_text(block_text(line))),
        }
    }
    let text = lines.join("\n");
    text.trim().to_string()
}

/// The line without the marker of a heading, quote, list, or to-do item.
fn block_text(line: &str) -> &str {
    if let Some(heading) = ["# ", "## ", "### "]
        .iter()
        .find_map(|marker| line.strip_prefix(marker))
    {
        return heading;
    }
    let mut text = line.trim_start();
    while let Some(quoted) = text.strip_prefix('>') {
        text = quoted.trim_start();
    }
    let Some(item) = ["- ", "* ", "+ "]
        .iter()
        .find_map(|marker| text.strip_prefix(marker))
    else {
        // A numbered item keeps its number, which carries meaning.
        return text;
    };
    ["[ ] ", "[x] ", "[X] "]
        .iter()
        .find_map(|checkbox| item.strip_prefix(checkbox))
        .unwrap_or(item)
}

fn inline_text(text: &str) -> String {
    let characters = text.chars().collect::<Vec<_>>();
    let mut plain = String::with_capacity(text.len());
    let mut index = 0;
    while let Some(&character) = characters.get(index) {
        let next = characters.get(index + 1).copied();
        match character {
            '\\' if next.is_some_and(|next| next.is_ascii_punctuation()) => {
                plain.extend(next);
                index += 2;
            }
            '`' => {
                let run = run_length(&characters, index);
                if let Some(end) = closing_run(&characters, index + run, run) {
                    plain.extend(&characters[index + run..end]);
                    index = end + run;
                } else {
                    plain.extend(&characters[index..index + run]);
                    index += run;
                }
            }
            '[' => {
                if let Some((label, end)) = link(&characters, index) {
                    plain.push_str(&inline_text(&label));
                    index = end;
                } else {
                    plain.push(character);
                    index += 1;
                }
            }
            '_' => index += 1,
            '*' | '~' | '+' if next == Some(character) => index += 2,
            _ => {
                plain.push(character);
                index += 1;
            }
        }
    }
    plain
}

fn run_length(characters: &[char], start: usize) -> usize {
    characters[start..]
        .iter()
        .take_while(|character| **character == characters[start])
        .count()
}

fn closing_run(characters: &[char], from: usize, length: usize) -> Option<usize> {
    let mut index = from;
    while index < characters.len() {
        if characters[index] != '`' {
            index += 1;
            continue;
        }
        let run = run_length(characters, index);
        if run == length {
            return Some(index);
        }
        index += run;
    }
    None
}

/// The label of the link that opens at `start`, and the index after it.
fn link(characters: &[char], start: usize) -> Option<(String, usize)> {
    let mut index = start + 1;
    while *characters.get(index)? != ']' {
        index += if characters[index] == '\\' { 2 } else { 1 };
    }
    let label = characters[start + 1..index].iter().collect();
    if characters.get(index + 1) != Some(&'(') {
        return None;
    }
    let length = characters[index + 2..]
        .iter()
        .position(|character| *character == ')')?;
    Some((label, index + 2 + length + 1))
}

#[cfg(test)]
mod tests {
    use super::plain_text;

    #[test]
    fn leaves_an_unformatted_message_as_it_was_typed() {
        assert_eq!(plain_text("2 * 3 ** 4 `x`", false), "2 * 3 ** 4 `x`");
    }

    #[test]
    fn drops_inline_markers_and_keeps_escaped_ones() {
        assert_eq!(
            plain_text(
                "**bold** _it_ ++under++ ~~gone~~ `a*b` [site](https://a.eu/x)",
                true
            ),
            "bold it under gone a*b site"
        );
        assert_eq!(
            plain_text(r"2 \* 3 \[x\] snake\_case C\+\+", true),
            "2 * 3 [x] snake_case C++"
        );
    }

    #[test]
    fn drops_block_markers() {
        assert_eq!(
            plain_text("> quoted\n- one\n1. two\n- [x] done\n\\- typed", true),
            "quoted\none\n1. two\ndone\n- typed"
        );
    }

    #[test]
    fn drops_heading_markers_and_keeps_typed_hashes() {
        assert_eq!(
            plain_text("# One\n### **Three**\n\\# typed\n#tag\n#### four", true),
            "One\nThree\n# typed\n#tag\n#### four"
        );
    }

    #[test]
    fn keeps_code_exactly_and_drops_its_fence() {
        assert_eq!(
            plain_text("Look:\n```rust\nlet a = *b; // **\n```\nok", true),
            "Look:\nlet a = *b; // **\nok"
        );
    }

    #[test]
    fn survives_unfinished_markers() {
        for text in ["[", "[a", "[a](", "`a", "\\", "[a\\", "```", "~", "é[ü"] {
            plain_text(text, true);
        }
    }
}

use pigeon_core::email_ast::{InlineSpan, InlineStyle};

/// Longer first cells are text of their own, not the name of what stands next to them.
const MAX_LABEL_CHARS: usize = 24;
const MIN_COLUMN_CHARS: usize = 4;
/// A long column takes no more than this, so that its neighbors keep some room.
const MAX_COLUMN_CHARS: usize = 36;
/// A longer word, such as an address, may break.
const MAX_WORD_CHARS: usize = 18;
/// Takes up no room on screen, but is not white space for Unicode.
const INVISIBLE: [char; 6] = [
    '\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}', '\u{feff}', '\u{034f}',
];

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TableLayout {
    /// One column of text that somebody framed with a table.
    Text(Vec<String>),
    /// Names and what they stand for, such as When and Where of an invitation.
    Details(Vec<(String, String)>),
    Data {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
        columns: Vec<TableColumn>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TableColumn {
    /// The share of the width, by how much the column has to say.
    pub weight: f32,
    /// How many letters have to stay next to each other.
    pub word_chars: usize,
    pub is_numeric: bool,
}

/// The text of a cell without the space around its lines. Line breaks inside it stay.
fn tidy(cell: &str) -> String {
    let lines: Vec<String> = cell
        .lines()
        .map(|line| {
            let visible: String = line
                .chars()
                .filter(|letter| !INVISIBLE.contains(letter))
                .collect();
            visible.trim().to_string()
        })
        .collect();
    let mut text = String::new();
    for line in lines {
        if line.is_empty() && (text.is_empty() || text.ends_with("\n\n")) {
            continue;
        }
        text.push_str(&line);
        text.push('\n');
    }
    text.trim_end().to_string()
}

fn is_number(cell: &str) -> bool {
    let has_digit = cell.chars().any(|letter| letter.is_ascii_digit());
    has_digit
        && cell
            .chars()
            .all(|letter| letter.is_ascii_digit() || " .,:%+-−()$€£¥₩".contains(letter))
}

fn longest_line(cell: &str) -> usize {
    cell.lines()
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(0)
}

/// Korean, Chinese and Japanese break between any two letters, so they make no long words.
fn can_break_at(letter: char) -> bool {
    letter.is_whitespace()
        || letter == '-'
        || matches!(letter, '\u{1100}'..='\u{11ff}' | '\u{2e80}'..='\u{9fff}' | '\u{ac00}'..='\u{d7ff}')
}

fn longest_word(cell: &str) -> usize {
    cell.split(can_break_at)
        .map(|word| word.chars().count())
        .max()
        .unwrap_or(0)
}

fn is_label(cell: &str) -> bool {
    !cell.contains('\n') && !is_number(cell) && cell.chars().count() <= MAX_LABEL_CHARS
}

/// Decides how a table is best read. Columns and rows that hold nothing are only there to keep a
/// distance in the sender's design, so they go. Returns `None` for a table without any text.
pub(crate) fn lay_out_table(headers: &[String], rows: &[Vec<String>]) -> Option<TableLayout> {
    let headers: Vec<String> = headers.iter().map(|cell| tidy(cell)).collect();
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| row.iter().map(|cell| tidy(cell)).collect::<Vec<_>>())
        .filter(|row| row.iter().any(|cell| !cell.is_empty()))
        .collect();
    let is_filled =
        |row: &Vec<String>, column: usize| row.get(column).is_some_and(|cell| !cell.is_empty());
    let column_count = rows
        .iter()
        .chain([&headers])
        .map(Vec::len)
        .max()
        .unwrap_or(0);
    let filled: Vec<usize> = (0..column_count)
        .filter(|column| {
            is_filled(&headers, *column) || rows.iter().any(|row| is_filled(row, *column))
        })
        .collect();
    let keep = |row: &Vec<String>| -> Vec<String> {
        filled
            .iter()
            .map(|column| row.get(*column).cloned().unwrap_or_default())
            .collect()
    };
    let has_headers = headers.iter().any(|cell| !cell.is_empty());
    let headers = if has_headers {
        keep(&headers)
    } else {
        Vec::new()
    };
    let rows: Vec<Vec<String>> = rows.iter().map(keep).collect();

    match filled.len() {
        0 => return None,
        1 => {
            let cells = headers.into_iter().chain(rows.into_iter().flatten());
            return Some(TableLayout::Text(
                cells.filter(|cell| !cell.is_empty()).collect(),
            ));
        }
        2 if !has_headers && rows.iter().all(|row| is_label(&row[0])) => {
            let details = rows.into_iter().filter_map(|row| {
                let mut cells = row.into_iter();
                Some((cells.next()?, cells.next()?))
            });
            return Some(TableLayout::Details(details.collect()));
        }
        _ => {}
    }
    let columns = (0..filled.len())
        .map(|column| {
            let cells = || {
                let values = rows.iter().map(move |row| &row[column]);
                values.filter(|cell| !cell.is_empty())
            };
            let longest = |measure: fn(&str) -> usize| {
                let texts = cells().chain(headers.get(column));
                texts.map(|cell| measure(cell)).max().unwrap_or(0)
            };
            TableColumn {
                weight: longest(longest_line).clamp(MIN_COLUMN_CHARS, MAX_COLUMN_CHARS) as f32,
                word_chars: longest(longest_word).clamp(MIN_COLUMN_CHARS, MAX_WORD_CHARS),
                is_numeric: cells().next().is_some() && cells().all(|cell| is_number(cell)),
            }
        })
        .collect();
    Some(TableLayout::Data {
        headers,
        rows,
        columns,
    })
}

/// Turns the web addresses in a text into links.
pub(crate) fn link_addresses(text: &str, style: InlineStyle) -> Vec<InlineSpan> {
    let plain = |text: &str| InlineSpan::Text {
        text: text.to_string(),
        style,
    };
    let mut spans = Vec::new();
    let mut rest = text;
    while let Some(start) = ["https://", "http://"]
        .into_iter()
        .filter_map(|scheme| rest.find(scheme))
        .min()
    {
        let (before, link) = rest.split_at(start);
        let end = link
            .find(|letter: char| letter.is_whitespace() || "<>\"".contains(letter))
            .unwrap_or(link.len());
        let href = link[..end].trim_end_matches(['.', ',', ';', ':', ')', '!', '?']);
        if !before.is_empty() {
            spans.push(plain(before));
        }
        spans.push(InlineSpan::Link {
            text: href.to_string(),
            href: href.to_string(),
            style,
        });
        rest = &link[href.len()..];
    }
    if !rest.is_empty() {
        spans.push(plain(rest));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(row: &[&str]) -> Vec<String> {
        row.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn an_invitation_reads_as_a_list_of_details() {
        let rows = [
            cells(&["", "\u{a0}", "When", "", "Fri Dec 25\n14:00 – 14:45 (KST)"]),
            cells(&["", "", "", "", "\u{200b}"]),
            cells(&["", "", "Where", "", "Seoul Room 4F"]),
            cells(&["", "", "", "", "Bring a badge"]),
        ];
        let blank_headers = cells(&["", " ", "", "", ""]);
        assert_eq!(
            lay_out_table(&blank_headers, &rows),
            Some(TableLayout::Details(vec![
                ("When".into(), "Fri Dec 25\n14:00 – 14:45 (KST)".into()),
                ("Where".into(), "Seoul Room 4F".into()),
                (String::new(), "Bring a badge".into()),
            ]))
        );
    }

    #[test]
    fn a_data_table_gives_each_column_the_room_it_needs() {
        let headers = cells(&["Item", "", "Qty", "Price"]);
        let rows = [
            cells(&[
                "A very long description of what was ordered here",
                "",
                "2",
                "₩12,000",
            ]),
            cells(&["Pen", "", "10", ""]),
        ];
        let Some(TableLayout::Data {
            headers,
            rows,
            columns,
        }) = lay_out_table(&headers, &rows)
        else {
            panic!("a table with headers stays a table");
        };
        assert_eq!(headers, cells(&["Item", "Qty", "Price"]));
        assert_eq!(rows[1], cells(&["Pen", "10", ""]));
        let weights = columns.iter().map(|column| column.weight);
        assert_eq!(weights.collect::<Vec<_>>(), [36.0, 4.0, 7.0]);
        let words = columns.iter().map(|column| column.word_chars);
        assert_eq!(words.collect::<Vec<_>>(), [11, 4, 7], "no broken words");
        let numeric = columns.iter().map(|column| column.is_numeric);
        assert_eq!(numeric.collect::<Vec<_>>(), [false, true, true]);
    }

    #[test]
    fn long_or_numeric_first_cells_are_not_labels() {
        let sentence = "This first cell is a whole sentence";
        for first in [sentence, "2026"] {
            let layout = lay_out_table(&[], &[cells(&[first, "Value"])]);
            assert!(matches!(layout, Some(TableLayout::Data { .. })), "{first}");
        }
        assert_eq!(
            lay_out_table(&[], &[cells(&["", "Only text"]), cells(&["", "More"])]),
            Some(TableLayout::Text(cells(&["Only text", "More"])))
        );
        assert_eq!(lay_out_table(&[], &[cells(&["", " "])]), None);
    }

    #[test]
    fn addresses_in_a_text_become_links_without_the_punctuation() {
        let spans = link_addresses(
            "Join at https://meet.google.com/abc-defg-hij.\nThanks",
            InlineStyle::default(),
        );
        let texts: Vec<(&str, bool)> = spans
            .iter()
            .map(|span| match span {
                InlineSpan::Link { text, .. } => (text.as_str(), true),
                InlineSpan::Text { text, .. } | InlineSpan::Code { text } => (text.as_str(), false),
            })
            .collect();
        assert_eq!(
            texts,
            [
                ("Join at ", false),
                ("https://meet.google.com/abc-defg-hij", true),
                (".\nThanks", false)
            ]
        );
    }
}

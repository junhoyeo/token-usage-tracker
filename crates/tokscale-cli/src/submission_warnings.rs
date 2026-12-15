use std::collections::{HashMap, HashSet};

enum WarningItem<'a> {
    Decrease {
        date: &'a str,
        client: &'a str,
        stored: &'a str,
        incoming: &'a str,
    },
    Disappeared {
        date: &'a str,
        client: &'a str,
        kept: &'a str,
    },
    ActiveTime {
        date: &'a str,
        stored: &'a str,
        incoming: &'a str,
    },
}

#[derive(Hash, PartialEq, Eq, Clone, Copy, Debug)]
enum GroupKey<'a> {
    Decrease(&'a str),
    Disappeared(&'a str),
    ActiveTime,
}

impl<'a> WarningItem<'a> {
    fn group_key(&self) -> GroupKey<'a> {
        match self {
            Self::Decrease { client, .. } => GroupKey::Decrease(client),
            Self::Disappeared { client, .. } => GroupKey::Disappeared(client),
            Self::ActiveTime { .. } => GroupKey::ActiveTime,
        }
    }

    fn date(&self) -> &'a str {
        match self {
            Self::Decrease { date, .. }
            | Self::Disappeared { date, .. }
            | Self::ActiveTime { date, .. } => date,
        }
    }

    fn format_detail(&self) -> String {
        match self {
            Self::Decrease {
                date,
                stored,
                incoming,
                ..
            } => format!("{date}: {stored} -> {incoming}"),
            Self::Disappeared { date, kept, .. } => format!("{date}: {kept}"),
            Self::ActiveTime {
                date,
                stored,
                incoming,
            } => format!("{date}: {stored} -> {incoming}"),
        }
    }
}

fn is_valid_client(client: &str) -> bool {
    !client.is_empty()
        && client
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn is_valid_numeric(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().any(|byte| byte.is_ascii_digit())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b',')
}

fn parse_daily_decrease(warning: &str) -> Option<WarningItem<'_>> {
    let (date, rest) = warning.strip_prefix("Day ")?.split_once(": Preserved ")?;
    let (client, rest) = rest.split_once(" because this same-device resubmit would reduce ")?;
    let (stored, incoming) = rest.strip_suffix('.')?.split_once(" tokens to ")?;
    if chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_err()
        || !is_valid_client(client)
        || !is_valid_numeric(stored)
        || !is_valid_numeric(incoming)
    {
        return None;
    }
    Some(WarningItem::Decrease {
        date,
        client,
        stored,
        incoming,
    })
}

fn parse_disappeared(warning: &str) -> Option<WarningItem<'_>> {
    let (date, rest) = warning.strip_prefix("Day ")?.split_once(": Preserved ")?;
    let (client, rest) =
        rest.split_once(" because it disappeared from this same-device resubmit; kept ")?;
    let kept = rest.strip_suffix(" tokens.")?;
    if chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_err()
        || !is_valid_client(client)
        || !is_valid_numeric(kept)
    {
        return None;
    }
    Some(WarningItem::Disappeared { date, client, kept })
}

fn parse_active_time(warning: &str) -> Option<WarningItem<'_>> {
    let (date, rest) = warning.strip_prefix("Day ")?.split_once(": Preserved ")?;
    let (stored, rest) =
        rest.split_once("ms active time because this same-device resubmit reported only ")?;
    let incoming = rest.strip_suffix("ms.")?;
    if chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_err()
        || !is_valid_numeric(stored)
        || !is_valid_numeric(incoming)
    {
        return None;
    }
    Some(WarningItem::ActiveTime {
        date,
        stored,
        incoming,
    })
}

fn parse_warning(warning: &str) -> Option<WarningItem<'_>> {
    parse_daily_decrease(warning)
        .or_else(|| parse_disappeared(warning))
        .or_else(|| parse_active_time(warning))
}

fn format_header(key: GroupKey<'_>, count: usize) -> String {
    match key {
        GroupKey::Decrease(client) => format!(
            "- Preserved {client}: {count} daily token decreases on this device (stored -> incoming):"
        ),
        GroupKey::Disappeared(client) => format!(
            "- Preserved {client}: {count} days missing from this device's resubmit (date: kept tokens):"
        ),
        GroupKey::ActiveTime => format!(
            "- Preserved active time: {count} daily decreases on this device (stored -> incoming ms):"
        ),
    }
}

/// Chronological first and last raw date strings of a non-empty group. Dates
/// are compared as parsed calendar dates so the range stays correct even when
/// a date string is not zero-padded; the parse cannot fail here because
/// `parse_warning` already validated every entry.
fn date_range<'a>(group: &[WarningItem<'a>]) -> (&'a str, &'a str) {
    let rank = |item: &WarningItem<'_>| {
        chrono::NaiveDate::parse_from_str(item.date(), "%Y-%m-%d").unwrap_or_default()
    };
    let first = group.iter().min_by(|a, b| rank(a).cmp(&rank(b)));
    let last = group.iter().max_by(|a, b| rank(a).cmp(&rank(b)));
    match (first, last) {
        (Some(first), Some(last)) => (first.date(), last.date()),
        _ => ("", ""),
    }
}

fn format_summary(key: GroupKey<'_>, count: usize, (first, last): (&str, &str)) -> String {
    match key {
        GroupKey::Decrease(client) => format!(
            "- Preserved {client}: {count} daily token decreases on this device from {first} through {last} (stored -> incoming)"
        ),
        GroupKey::Disappeared(client) => format!(
            "- Preserved {client}: {count} days missing from this device's resubmit from {first} through {last}"
        ),
        GroupKey::ActiveTime => format!(
            "- Preserved active time: {count} daily decreases on this device from {first} through {last} (stored -> incoming ms)"
        ),
    }
}

/// Compact known preservation warnings (token decrease, missing clients, and
/// active-time); preserve every value and leave other server messages
/// unchanged.
///
/// By default a group of at least four same-reason entries renders as one
/// bounded summary line: client, reason, affected day count, and date range.
/// When any group was summarized, exactly one hint for viewing every date and
/// value via `--debug` is appended. With `debug`, the group instead lists
/// every date and value in order, two details per line, with no hint.
/// Smaller groups and unrecognized warnings print verbatim in both modes, and
/// each reason class keeps its own group.
pub(crate) fn compact(warnings: &[String], debug: bool) -> Vec<String> {
    const MIN_GROUP: usize = 4;
    const DETAILS_PER_LINE: usize = 2;

    let mut groups: HashMap<GroupKey<'_>, Vec<WarningItem<'_>>> = HashMap::new();
    for warning in warnings {
        if let Some(item) = parse_warning(warning) {
            groups.entry(item.group_key()).or_default().push(item);
        }
    }

    let mut lines = Vec::new();
    let mut emitted = HashSet::new();
    let mut summarized = false;
    for warning in warnings {
        if let Some(item) = parse_warning(warning) {
            let key = item.group_key();
            let group = &groups[&key];
            if group.len() >= MIN_GROUP {
                if emitted.insert(key) {
                    if debug {
                        lines.push(format_header(key, group.len()));
                        for chunk in group.chunks(DETAILS_PER_LINE) {
                            let details = chunk
                                .iter()
                                .map(|entry| entry.format_detail())
                                .collect::<Vec<_>>()
                                .join(" | ");
                            lines.push(format!("  {details}"));
                        }
                    } else {
                        lines.push(format_summary(key, group.len(), date_range(group)));
                        summarized = true;
                    }
                }
                continue;
            }
        }
        lines.push(format!("- {warning}"));
    }
    if summarized {
        lines.push("  Run with --debug to see every date and value.".to_string());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_and_unrecognized_warnings_are_unchanged() {
        let warnings = vec![
            "Day 2026-05-01: Preserved hermes because this same-device resubmit would reduce 1,000 tokens to 900.".to_string(),
            "Day 2026-05-02: Preserved hermes because this same-device resubmit would reduce 1,000 tokens to 900.".to_string(),
            "Day 2026-05-03: Preserved hermes because this same-device resubmit would reduce 1,000 tokens to 900.".to_string(),
            "Day 2026-05-02: Preserved hermes because this same-device resubmit would reduce unknown tokens to 1.".to_string(),
            "Day 2026-02-30: Preserved hermes because this same-device resubmit would reduce 100 tokens to 1.".to_string(),
            "Day 2026-05-02: Preserved hermes because this same-device resubmit would reduce 100 tokens to 1. Extra detail.".to_string(),
            "Day 2026-03-27: Preserved opencode because it disappeared from this same-device resubmit; kept 58,503,692 tokens.".to_string(),
            "Day 2026-03-28: Preserved opencode because it disappeared from this same-device resubmit; kept 10,000 tokens.".to_string(),
            "Day 2026-03-29: Preserved opencode because it disappeared from this same-device resubmit; kept 20,000 tokens.".to_string(),
            "Day 2026-03-30: Preserved opencode because it disappeared from this same-device resubmit; kept unknown tokens.".to_string(),
            "Day 2026-02-30: Preserved opencode because it disappeared from this same-device resubmit; kept 50 tokens.".to_string(),
            "Day 2026-10-14: Preserved 116300880ms active time because this same-device resubmit reported only 20206166ms.".to_string(),
            "Day 2026-10-15: Preserved 90000000ms active time because this same-device resubmit reported only 10000000ms.".to_string(),
            "Day 2026-10-16: Preserved 80000000ms active time because this same-device resubmit reported only 5000000ms.".to_string(),
            "Day 2026-10-17: Preserved invalidms active time because this same-device resubmit reported only 10ms.".to_string(),
            "Day 2026-02-30: Preserved 100ms active time because this same-device resubmit reported only 10ms.".to_string(),
            "Ignored Amp changes.".to_string(),
        ];
        let expected: Vec<String> = warnings
            .iter()
            .map(|warning| format!("- {warning}"))
            .collect();
        assert_eq!(compact(&warnings, false), expected);
        assert_eq!(compact(&warnings, true), expected);
    }

    #[test]
    fn groups_each_client_without_losing_dates_or_values() {
        let warnings: Vec<String> = ["hermes", "grok"]
            .into_iter()
            .flat_map(|client| {
                (1..=4).map(move |day| format!("Day 2026-05-{day:02}: Preserved {client} because this same-device resubmit would reduce 1,{day}00 tokens to {day}."))
            })
            .collect();
        let lines = compact(&warnings, true);
        assert_eq!(lines.len(), 6);
        for client in ["hermes", "grok"] {
            assert!(lines
                .iter()
                .any(|line| line.contains(&format!("Preserved {client}: 4 daily"))));
        }
        for day in 1..=4 {
            let detail = format!("2026-05-{day:02}: 1,{day}00 -> {day}");
            assert_eq!(
                lines.iter().filter(|line| line.contains(&detail)).count(),
                2
            );
        }
    }

    #[test]
    fn groups_disappeared_clients_per_client() {
        let warnings: Vec<String> = ["opencode", "codex"]
            .into_iter()
            .flat_map(|client| {
                (1..=4).map(move |day| {
                    format!("Day 2026-03-{day:02}: Preserved {client} because it disappeared from this same-device resubmit; kept {day},503,692 tokens.")
                })
            })
            .collect();
        let lines = compact(&warnings, true);
        assert_eq!(lines.len(), 6);
        for client in ["opencode", "codex"] {
            assert!(lines.iter().any(|line| line.contains(&format!(
                "Preserved {client}: 4 days missing from this device's resubmit"
            ))));
        }
        for day in 1..=4 {
            let detail = format!("2026-03-{day:02}: {day},503,692");
            assert_eq!(
                lines.iter().filter(|line| line.contains(&detail)).count(),
                2
            );
        }
    }

    #[test]
    fn groups_active_time_preservation_warnings() {
        let warnings: Vec<String> = (1..=4)
            .map(|day| {
                format!("Day 2026-10-{day:02}: Preserved {day}16300880ms active time because this same-device resubmit reported only {day}0206166ms.")
            })
            .collect();
        let lines = compact(&warnings, true);
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().any(|line| line.contains(
            "Preserved active time: 4 daily decreases on this device (stored -> incoming ms):"
        )));
        for day in 1..=4 {
            let detail = format!("2026-10-{day:02}: {day}16300880 -> {day}0206166");
            assert_eq!(
                lines.iter().filter(|line| line.contains(&detail)).count(),
                1
            );
        }
    }

    #[test]
    fn mixed_preservation_warnings_keep_relative_order_and_unrecognized() {
        let mut warnings = Vec::new();
        // 4 disappeared warnings for codex (compacted)
        for day in 1..=4 {
            warnings.push(format!("Day 2026-03-{day:02}: Preserved codex because it disappeared from this same-device resubmit; kept {day},000 tokens."));
        }
        // 2 decrease warnings for zcode (< 4, uncompacted)
        warnings.push("Day 2026-04-01: Preserved zcode because this same-device resubmit would reduce 500 tokens to 400.".to_string());
        warnings.push("Day 2026-04-02: Preserved zcode because this same-device resubmit would reduce 500 tokens to 400.".to_string());
        // 1 unrecognized warning
        warnings.push(
            "Ignored Amp changes because this snapshot cannot advance the device high-water."
                .to_string(),
        );
        // 4 active-time warnings (compacted)
        for day in 1..=4 {
            warnings.push(format!("Day 2026-05-{day:02}: Preserved {day}000ms active time because this same-device resubmit reported only {day}00ms."));
        }
        // 1 disappeared warning for opencode (< 4, uncompacted)
        warnings.push("Day 2026-06-01: Preserved opencode because it disappeared from this same-device resubmit; kept 999 tokens.".to_string());

        let lines = compact(&warnings, true);
        // Header for codex disappeared
        assert!(lines[0].contains("Preserved codex: 4 days missing from this device's resubmit"));
        assert!(lines[1].contains("2026-03-01: 1,000 | 2026-03-02: 2,000"));
        assert!(lines[2].contains("2026-03-03: 3,000 | 2026-03-04: 4,000"));
        // Uncompacted zcode decrease warnings
        assert_eq!(
            lines[3],
            "- Day 2026-04-01: Preserved zcode because this same-device resubmit would reduce 500 tokens to 400."
        );
        assert_eq!(
            lines[4],
            "- Day 2026-04-02: Preserved zcode because this same-device resubmit would reduce 500 tokens to 400."
        );
        // Unrecognized warning
        assert_eq!(
            lines[5],
            "- Ignored Amp changes because this snapshot cannot advance the device high-water."
        );
        // Header for active time
        assert!(lines[6].contains("Preserved active time: 4 daily decreases on this device"));
        assert!(lines[7].contains("2026-05-01: 1000 -> 100 | 2026-05-02: 2000 -> 200"));
        assert!(lines[8].contains("2026-05-03: 3000 -> 300 | 2026-05-04: 4000 -> 400"));
        // Uncompacted opencode disappeared warning
        assert_eq!(
            lines[9],
            "- Day 2026-06-01: Preserved opencode because it disappeared from this same-device resubmit; kept 999 tokens."
        );
        assert_eq!(lines.len(), 10);
    }

    #[test]
    fn default_large_decrease_group_is_one_bounded_summary_line() {
        let mut warnings: Vec<String> = (1..=5)
            .map(|day| {
                format!("Day 2026-05-{day:02}: Preserved hermes because this same-device resubmit would reduce 1,{day}00 tokens to {day}.")
            })
            .collect();
        warnings.push(
            "Ignored Amp changes because this snapshot cannot advance the device high-water."
                .to_string(),
        );
        let lines = compact(&warnings, false);
        assert_eq!(
            lines,
            vec![
                "- Preserved hermes: 5 daily token decreases on this device from 2026-05-01 through 2026-05-05 (stored -> incoming)".to_string(),
                "- Ignored Amp changes because this snapshot cannot advance the device high-water.".to_string(),
                "  Run with --debug to see every date and value.".to_string(),
            ]
        );
    }

    #[test]
    fn default_large_disappeared_group_is_one_bounded_summary_line() {
        let warnings: Vec<String> = (1..=4)
            .map(|day| {
                format!("Day 2026-03-{day:02}: Preserved opencode because it disappeared from this same-device resubmit; kept {day},000 tokens.")
            })
            .collect();
        let lines = compact(&warnings, false);
        assert_eq!(
            lines,
            vec![
                "- Preserved opencode: 4 days missing from this device's resubmit from 2026-03-01 through 2026-03-04".to_string(),
                "  Run with --debug to see every date and value.".to_string(),
            ]
        );
    }

    #[test]
    fn default_large_active_time_group_is_one_bounded_summary_line() {
        let warnings: Vec<String> = (1..=4)
            .map(|day| {
                format!("Day 2026-10-{day:02}: Preserved {day}16300880ms active time because this same-device resubmit reported only {day}0206166ms.")
            })
            .collect();
        let lines = compact(&warnings, false);
        assert_eq!(
            lines,
            vec![
                "- Preserved active time: 4 daily decreases on this device from 2026-10-01 through 2026-10-04 (stored -> incoming ms)".to_string(),
                "  Run with --debug to see every date and value.".to_string(),
            ]
        );
    }

    #[test]
    fn default_mixed_output_is_bounded_and_keeps_small_groups_and_unrecognized() {
        let mut warnings = Vec::new();
        // 4 disappeared warnings for codex (large -> one summary line)
        for day in 1..=4 {
            warnings.push(format!("Day 2026-03-{day:02}: Preserved codex because it disappeared from this same-device resubmit; kept {day},000 tokens."));
        }
        // 2 decrease warnings for zcode (< 4, verbatim)
        warnings.push("Day 2026-04-01: Preserved zcode because this same-device resubmit would reduce 500 tokens to 400.".to_string());
        warnings.push("Day 2026-04-02: Preserved zcode because this same-device resubmit would reduce 500 tokens to 400.".to_string());
        // 1 unrecognized warning
        warnings.push(
            "Ignored Amp changes because this snapshot cannot advance the device high-water."
                .to_string(),
        );
        // 4 active-time warnings (large -> one summary line)
        for day in 1..=4 {
            warnings.push(format!("Day 2026-05-{day:02}: Preserved {day}000ms active time because this same-device resubmit reported only {day}00ms."));
        }
        // 1 disappeared warning for opencode (< 4, verbatim)
        warnings.push("Day 2026-06-01: Preserved opencode because it disappeared from this same-device resubmit; kept 999 tokens.".to_string());

        let lines = compact(&warnings, false);
        assert_eq!(
            lines[0],
            "- Preserved codex: 4 days missing from this device's resubmit from 2026-03-01 through 2026-03-04"
        );
        assert_eq!(
            lines[1],
            "- Day 2026-04-01: Preserved zcode because this same-device resubmit would reduce 500 tokens to 400."
        );
        assert_eq!(
            lines[2],
            "- Day 2026-04-02: Preserved zcode because this same-device resubmit would reduce 500 tokens to 400."
        );
        assert_eq!(
            lines[3],
            "- Ignored Amp changes because this snapshot cannot advance the device high-water."
        );
        assert_eq!(
            lines[4],
            "- Preserved active time: 4 daily decreases on this device from 2026-05-01 through 2026-05-04 (stored -> incoming ms)"
        );
        assert_eq!(
            lines[5],
            "- Day 2026-06-01: Preserved opencode because it disappeared from this same-device resubmit; kept 999 tokens."
        );
        assert_eq!(lines[6], "  Run with --debug to see every date and value.");
        assert_eq!(lines.len(), 7);
        assert_eq!(
            lines.iter().filter(|line| line.contains("--debug")).count(),
            1,
            "exactly one --debug hint: {lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains(" | ")),
            "default output must not list per-day details: {lines:?}"
        );
    }

    fn sequential_dates(start: &str, count: usize) -> Vec<String> {
        let start = chrono::NaiveDate::parse_from_str(start, "%Y-%m-%d").unwrap();
        (0..count)
            .map(|offset| {
                (start + chrono::Duration::days(offset as i64))
                    .format("%Y-%m-%d")
                    .to_string()
            })
            .collect()
    }

    /// Regression for issue #1803: a full-history submit printed 139 daily
    /// entries across four preservation groups (25 + 21 + 43 missing-client
    /// dates and 50 active-time decreases) with an unrelated warning
    /// interleaved. Default output must stay bounded while keeping the
    /// unrelated warning, and `--debug` must retain all 139 entries in order.
    #[test]
    fn issue_group_sizes_default_is_bounded_and_debug_keeps_all_139_entries_in_order() {
        let nova_dates = sequential_dates("2026-01-01", 25);
        let quill_dates = sequential_dates("2026-02-01", 21);
        let atlas_dates = sequential_dates("2026-03-01", 43);
        let active_dates = sequential_dates("2026-04-01", 50);
        assert_eq!(
            nova_dates.len() + quill_dates.len() + atlas_dates.len() + active_dates.len(),
            139
        );

        let mut warnings: Vec<String> = Vec::new();
        for date in &nova_dates {
            warnings.push(format!("Day {date}: Preserved nova because it disappeared from this same-device resubmit; kept 1,000 tokens."));
        }
        for date in &quill_dates {
            warnings.push(format!("Day {date}: Preserved quill because it disappeared from this same-device resubmit; kept 2,000 tokens."));
        }
        warnings.push(
            "Ignored Amp changes because this snapshot cannot advance the device high-water."
                .to_string(),
        );
        for date in &atlas_dates {
            warnings.push(format!("Day {date}: Preserved atlas because it disappeared from this same-device resubmit; kept 3,000 tokens."));
        }
        for date in &active_dates {
            warnings.push(format!("Day {date}: Preserved 100000ms active time because this same-device resubmit reported only 90000ms."));
        }

        let default_lines = compact(&warnings, false);
        assert_eq!(default_lines.len(), 6);
        assert_eq!(
            default_lines[0],
            "- Preserved nova: 25 days missing from this device's resubmit from 2026-01-01 through 2026-01-25"
        );
        assert_eq!(
            default_lines[1],
            "- Preserved quill: 21 days missing from this device's resubmit from 2026-02-01 through 2026-02-21"
        );
        assert_eq!(
            default_lines[2],
            "- Ignored Amp changes because this snapshot cannot advance the device high-water."
        );
        assert_eq!(
            default_lines[3],
            "- Preserved atlas: 43 days missing from this device's resubmit from 2026-03-01 through 2026-04-12"
        );
        assert_eq!(
            default_lines[4],
            "- Preserved active time: 50 daily decreases on this device from 2026-04-01 through 2026-05-20 (stored -> incoming ms)"
        );
        assert_eq!(
            default_lines[5],
            "  Run with --debug to see every date and value."
        );
        assert_eq!(
            default_lines
                .iter()
                .filter(|line| line.contains("--debug"))
                .count(),
            1,
            "exactly one --debug hint: {default_lines:?}"
        );

        let debug_lines = compact(&warnings, true);
        // 4 headers + 13/11/22/25 detail lines + 1 unrelated warning.
        assert_eq!(debug_lines.len(), 76);
        // nova fills 0..14, quill 14..26, so the unrelated warning lands at 26.
        assert_eq!(
            debug_lines[26],
            "- Ignored Amp changes because this snapshot cannot advance the device high-water."
        );

        // Every one of the 139 entries survives in --debug output, once, and
        // each group's days stay in ascending order.
        let mut previous_hit: Option<usize> = None;
        for (dates, kept) in [
            (&nova_dates, Some("1,000")),
            (&quill_dates, Some("2,000")),
            (&atlas_dates, Some("3,000")),
            (&active_dates, None),
        ] {
            for date in dates {
                let detail = match kept {
                    Some(kept) => format!("{date}: {kept}"),
                    None => format!("{date}: 100000 -> 90000"),
                };
                let hits: Vec<usize> = debug_lines
                    .iter()
                    .enumerate()
                    .filter(|(_, line)| line.contains(&detail))
                    .map(|(index, _)| index)
                    .collect();
                assert_eq!(hits.len(), 1, "{detail}");
                let hit = hits[0];
                if let Some(previous) = previous_hit {
                    // Two details share a line, so equal indices are in order.
                    assert!(hit >= previous, "{detail} out of order");
                }
                previous_hit = Some(hit);
            }
            previous_hit = None;
        }
    }
}

//! Helpers for DTEK outage group identifiers (`GPV14.1`, `GPV1001.2`, ...).

use std::cmp::Ordering;
use std::collections::BTreeMap;

/// DTEK encodes groups of the "Центральна енергетична компанія" (ЦЕК) as GPV1001.x and up.
const CEK_BASE: u32 = 1000;

/// Parse `GPV14.1` into `(14, 1)`.
pub fn parse_group(id: &str) -> Option<(u32, u32)> {
    let rest = id.strip_prefix("GPV").unwrap_or(id);
    let (major, minor) = rest.split_once('.')?;
    Some((major.trim().parse().ok()?, minor.trim().parse().ok()?))
}

/// Whether the group is a ЦЕК group.
pub fn is_cek(id: &str) -> bool {
    parse_group(id).is_some_and(|(major, _)| major > CEK_BASE)
}

/// Natural ordering: 1.1 < 1.2 < 2.1 < 10.1 < ЦЕК groups; unknown ids last (lexicographic).
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    match (parse_group(a), parse_group(b)) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.cmp(b),
    }
}

/// Sort group ids naturally in place.
pub fn sort_groups(groups: &mut [String]) {
    groups.sort_by(|a, b| natural_cmp(a, b));
}

/// Compact label for buttons: `14.1`, `ЦЕК 2.1`.
pub fn short_label(id: &str) -> String {
    match parse_group(id) {
        Some((major, minor)) if major > CEK_BASE => format!("ЦЕК {}.{}", major - CEK_BASE, minor),
        Some((major, minor)) => format!("{}.{}", major, minor),
        None => id.to_string(),
    }
}

/// Full display name, preferring the name DTEK publishes (`preset.sch_names`).
pub fn display_name(id: &str, names: &BTreeMap<String, String>) -> String {
    if let Some(name) = names.get(id).filter(|n| !n.trim().is_empty()) {
        return name.clone();
    }
    match parse_group(id) {
        Some((major, minor)) if major > CEK_BASE => format!("ЦЕК {}.{}", major - CEK_BASE, minor),
        Some((major, minor)) => format!("Черга {}.{}", major, minor),
        None => id.to_string(),
    }
}

/// Resolve user input such as `3.2`, `gpv3.2`, `Черга 3.2` into a canonical `GPV3.2`.
pub fn normalize_group_input(input: &str) -> Option<String> {
    let cleaned: String = input
        .trim()
        .to_uppercase()
        .replace("ЧЕРГА", "")
        .replace("ГРУПА", "")
        .replace(',', ".")
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let cek = cleaned.starts_with("ЦЕК");
    let cleaned = cleaned.trim_start_matches("ЦЕК");
    let (major, minor) = parse_group(cleaned)?;
    let major = if cek && major < CEK_BASE {
        major + CEK_BASE
    } else {
        major
    };
    Some(format!("GPV{}.{}", major, minor))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_sorting() {
        let mut g: Vec<String> = [
            "GPV10.1",
            "GPV2.1",
            "GPV1.2",
            "GPV1001.1",
            "GPV1.1",
            "GPV18.1",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        sort_groups(&mut g);
        assert_eq!(
            g,
            vec![
                "GPV1.1",
                "GPV1.2",
                "GPV2.1",
                "GPV10.1",
                "GPV18.1",
                "GPV1001.1"
            ]
        );
    }

    #[test]
    fn labels() {
        assert_eq!(short_label("GPV14.1"), "14.1");
        assert_eq!(short_label("GPV1002.1"), "ЦЕК 2.1");
        let names = BTreeMap::from([("GPV3.2".to_string(), "Черга 3.2".to_string())]);
        assert_eq!(display_name("GPV3.2", &names), "Черга 3.2");
        assert_eq!(display_name("GPV7.1", &names), "Черга 7.1");
    }

    #[test]
    fn input_normalization() {
        assert_eq!(normalize_group_input("3.2").as_deref(), Some("GPV3.2"));
        assert_eq!(
            normalize_group_input(" gpv14.1 ").as_deref(),
            Some("GPV14.1")
        );
        assert_eq!(
            normalize_group_input("Черга 5,1").as_deref(),
            Some("GPV5.1")
        );
        assert_eq!(
            normalize_group_input("ЦЕК 2.1").as_deref(),
            Some("GPV1002.1")
        );
        assert_eq!(normalize_group_input("abc"), None);
    }
}

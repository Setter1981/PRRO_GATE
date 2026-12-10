//! Which rows a paginated list shows (the register's journal, its shifts): the page asked
//! for, the window fetched, the cut, and the newer / older links. Kept apart from the page
//! rendering so the mutation gate keeps covering it.

use std::collections::HashMap;

/// The page asked for by `?page=`: 1 when absent, not a number or below 1; at most `max`.
pub fn page_number(q: &HashMap<String, String>, max: u32) -> u32 {
    q.get("page")
        .and_then(|p| p.parse().ok())
        .filter(|p| *p >= 1)
        .unwrap_or(1)
        .min(max)
}

/// `(limit, offset)` to fetch page `page` (1-based) of `size` rows: one row more than the
/// page holds, which tells whether an older page exists.
pub fn window(page: u32, size: u32) -> (u32, u32) {
    (size + 1, (page - 1).saturating_mul(size))
}

/// Cut rows fetched with [`window`] down to the page; `true` when an older page exists.
pub fn cut<T>(rows: &mut Vec<T>, size: u32) -> bool {
    let older = rows.len() > size as usize;
    rows.truncate(size as usize);
    older
}

/// The newer / older links of page `page` of `base` (`base` already escaped).
pub fn links(base: &str, page: u32, has_older: bool) -> String {
    let mut out = String::from("<div class=\"pager\">");
    if page > 1 {
        out.push_str(&format!(
            "<a href=\"{base}?page={}\">← Новіші</a>",
            page - 1
        ));
    }
    if has_older {
        out.push_str(&format!(
            "<a href=\"{base}?page={}\">Старіші →</a>",
            page + 1
        ));
    }
    out.push_str("</div>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(page: &str) -> HashMap<String, String> {
        HashMap::from([("page".to_string(), page.to_string())])
    }

    #[test]
    fn page_number_defaults_and_bounds() {
        assert_eq!(page_number(&HashMap::new(), 100), 1);
        assert_eq!(page_number(&q("0"), 100), 1);
        assert_eq!(page_number(&q("1"), 100), 1);
        assert_eq!(page_number(&q("7"), 100), 7);
        assert_eq!(page_number(&q("x"), 100), 1);
        assert_eq!(page_number(&q("500"), 100), 100);
    }

    #[test]
    fn window_fetches_one_extra_row() {
        assert_eq!(window(1, 20), (21, 0));
        assert_eq!(window(2, 20), (21, 20));
        assert_eq!(window(3, 50), (51, 100));
    }

    #[test]
    fn cut_reports_an_older_page_only_when_a_row_is_left_over() {
        let mut exact: Vec<u8> = vec![0; 20];
        assert!(!cut(&mut exact, 20));
        assert_eq!(exact.len(), 20);
        let mut more: Vec<u8> = vec![0; 21];
        assert!(cut(&mut more, 20));
        assert_eq!(more.len(), 20);
        let mut fewer: Vec<u8> = vec![0; 3];
        assert!(!cut(&mut fewer, 20));
        assert_eq!(fewer.len(), 3);
    }

    #[test]
    fn links_point_to_the_neighbour_pages() {
        let first = links("/x", 1, true);
        assert!(!first.contains("Новіші") && first.contains("href=\"/x?page=2\""));
        let middle = links("/x", 3, true);
        assert!(middle.contains("href=\"/x?page=2\"") && middle.contains("href=\"/x?page=4\""));
        let last = links("/x", 2, false);
        assert!(last.contains("href=\"/x?page=1\"") && !last.contains("Старіші"));
    }
}

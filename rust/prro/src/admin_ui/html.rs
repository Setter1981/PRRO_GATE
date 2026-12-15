//! HTML building blocks: THE escaping helper, the page layout, the stylesheet and the
//! value formatters (money, Kyiv time, durations).
//!
//! Rule: every value that did not come from a literal in this crate goes through [`esc`]
//! before it reaches a page. Pages are built with `format!`/`push_str` over literals and
//! `esc(...)` results only.

use chrono::{DateTime, Utc};
use chrono_tz::Europe::Kiev;

/// Escape `s` for use in HTML text AND in a double- or single-quoted attribute value.
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '`' => out.push_str("&#96;"),
            '=' => out.push_str("&#61;"),
            // Control characters other than tab / newline have no business on a page.
            c if c.is_control() && c != '\n' && c != '\t' => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
    out
}

/// The stylesheet (served at `/static/app.css`; the CSP admits only same-origin styles).
pub const CSS: &str = r#"
:root{--bg:#f4f5f7;--card:#fff;--text:#1d2330;--muted:#5d6678;--line:#dde1e8;
--ok:#16794a;--ok-bg:#e3f5ea;--warn:#8a5a00;--warn-bg:#fff3d6;--bad:#a61b1b;--bad-bg:#fde5e5;
--info:#1f4fa3;--info-bg:#e5eeff;--accent:#2457c5}
@media (prefers-color-scheme:dark){:root{--bg:#14171d;--card:#1d222b;--text:#e8ebf1;--muted:#9aa3b5;
--line:#2f3642;--ok:#6fdc9f;--ok-bg:#163526;--warn:#f3c460;--warn-bg:#3a2e12;--bad:#ff8f8f;
--bad-bg:#3d1b1b;--info:#9cbcff;--info-bg:#1b2843;--accent:#7ea2ff}}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--text);
font:16px/1.5 system-ui,-apple-system,"Segoe UI",Roboto,"Noto Sans","Helvetica Neue",Arial,sans-serif}
header.top{background:var(--card);border-bottom:1px solid var(--line);padding:10px 16px;
display:flex;flex-wrap:wrap;gap:8px 16px;align-items:center;justify-content:space-between}
header.top .brand{font-weight:700}
nav{display:flex;flex-wrap:wrap;gap:8px 14px;align-items:center}
nav a{color:var(--accent);text-decoration:none}
main{max-width:1100px;margin:0 auto;padding:16px}
h1{font-size:1.4rem;margin:.2rem 0 1rem}h2{font-size:1.15rem;margin:1.6rem 0 .6rem}
.grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(310px,1fr));gap:14px}
.card{background:var(--card);border:1px solid var(--line);border-radius:12px;padding:14px 16px}
.card h2{margin:0 0 .4rem;font-size:1.1rem}
.sub{color:var(--muted);font-size:.9rem;margin:0 0 .6rem}
dl{display:grid;grid-template-columns:max-content 1fr;gap:4px 12px;margin:0}
dt{color:var(--muted)}dd{margin:0}
.badge{display:inline-block;padding:1px 9px;border-radius:999px;font-size:.88rem;font-weight:600;
border:1px solid currentColor}
.ok{color:var(--ok);background:var(--ok-bg)}.warn{color:var(--warn);background:var(--warn-bg)}
.bad{color:var(--bad);background:var(--bad-bg)}.info{color:var(--info);background:var(--info-bg)}
.neutral{color:var(--muted)}
ul.attn{margin:.5rem 0 0;padding-left:1.1rem}ul.attn li{margin:.15rem 0}
.banner{border-radius:12px;padding:12px 16px;margin:0 0 16px;border:1px solid currentColor}
.banner form{display:flex;flex-wrap:wrap;gap:8px;align-items:end;margin-top:8px;color:var(--text)}
label{display:block;font-size:.9rem;color:var(--muted)}
input{font:inherit;padding:7px 10px;border:1px solid var(--line);border-radius:8px;
background:var(--card);color:var(--text);width:9rem}
button{font:inherit;padding:7px 14px;border-radius:8px;border:1px solid var(--accent);
background:var(--accent);color:#fff;cursor:pointer}
button.link{background:none;border:none;color:var(--accent);padding:0}
.table-wrap{overflow-x:auto;background:var(--card);border:1px solid var(--line);border-radius:12px}
table{border-collapse:collapse;width:100%;font-size:.93rem}
th,td{text-align:left;padding:7px 10px;border-bottom:1px solid var(--line);vertical-align:top}
th{color:var(--muted);font-weight:600}
td.num{text-align:right;white-space:nowrap}
.pager{display:flex;gap:16px;margin:10px 0}
.pager a{color:var(--accent)}
.login{max-width:360px;margin:10vh auto}
.login form{display:grid;gap:10px}
.login input{width:100%}
.stack{display:grid;gap:10px;max-width:360px}.stack input{width:100%}
.err{color:var(--bad)}
.more{display:inline-block;margin-top:.6rem;color:var(--accent)}
.mono{font-family:ui-monospace,SFMono-Regular,Consolas,monospace;font-size:.88rem;word-break:break-all}
.small{font-size:.85rem;color:var(--muted)}
.row-form{display:flex;flex-wrap:wrap;gap:8px;align-items:end}.row-form .wide{flex-basis:100%}
input[type=checkbox],input[type=radio]{width:auto}input[type=file]{width:100%}
fieldset{border:1px solid var(--line);border-radius:8px}
textarea.report{display:block;width:100%;min-height:26rem;margin-top:10px;padding:10px;
font-family:ui-monospace,SFMono-Regular,Consolas,monospace;font-size:.85rem;line-height:1.4;
white-space:pre;overflow:auto;background:var(--card);color:var(--text);
border:1px solid var(--line);border-radius:8px}
footer.foot{max-width:1100px;margin:0 auto;padding:8px 16px 20px;color:var(--muted);font-size:.8rem}
"#;

/// The program's version and build, as the footer and the diagnostics report give it:
/// `prro 0.1.0 (windows x86_64)` — the version `prro version` prints, the platform it was
/// built for, and `debug` for a debug build.
pub fn program_version() -> String {
    format!(
        "prro {} ({} {}{})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        if cfg!(debug_assertions) {
            ", debug"
        } else {
            ""
        }
    )
}

/// The full page: `title` and `body_html` (already built from escaped parts).
/// `nav_csrf` = `Some(token)` for a signed-in page (nav + sign-out form), `None` for the
/// sign-in page. `refresh_secs` adds a meta refresh.
pub fn page(
    title: &str,
    nav_csrf: Option<&str>,
    refresh_secs: Option<u32>,
    body_html: &str,
) -> String {
    let refresh = refresh_secs
        .map(|s| format!("<meta http-equiv=\"refresh\" content=\"{s}\">"))
        .unwrap_or_default();
    let nav = match nav_csrf {
        Some(csrf) => format!(
            "<nav><a href=\"/\">Каси</a><a href=\"/nova-kasa\">Нова каса</a>\
             <a href=\"/shliuz\">Шлюз</a><a href=\"/problemy\">Журнал проблем</a><a href=\"/pin\">Змінити PIN</a>\
             <form method=\"post\" action=\"/logout\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
             <button class=\"link\" type=\"submit\">Вийти</button></form></nav>",
            esc(csrf)
        ),
        None => String::new(),
    };
    format!(
        "<!doctype html><html lang=\"uk\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         {refresh}<title>{} — ПРРО шлюз</title>\
         <link rel=\"stylesheet\" href=\"/static/app.css\"></head><body>\
         <header class=\"top\"><span class=\"brand\">ПРРО шлюз · адміністрування</span>{nav}</header>\
         <main>{body_html}</main><footer class=\"foot\">{}</footer></body></html>",
        esc(title),
        esc(&program_version())
    )
}

/// `kop` kopecks as hryvnias: `1234567` → `12 345,67 грн`.
pub fn money(kop: i64) -> String {
    let neg = kop < 0;
    let abs = kop.unsigned_abs();
    let whole = (abs / 100).to_string();
    let mut grouped = String::new();
    for (i, ch) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i).is_multiple_of(3) {
            grouped.push('\u{a0}');
        }
        grouped.push(ch);
    }
    format!(
        "{}{},{:02}\u{a0}грн",
        if neg { "−" } else { "" },
        grouped,
        abs % 100
    )
}

/// Parse a stored timestamp: RFC 3339, or SQLite's `CURRENT_TIMESTAMP` form (UTC).
pub fn parse_utc(s: &str) -> Option<DateTime<Utc>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t.with_timezone(&Utc));
    }
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|n| n.and_utc())
}

/// `t` in Kyiv time, `09.12.2026 14:05`.
pub fn kyiv(t: DateTime<Utc>) -> String {
    t.with_timezone(&Kiev).format("%d.%m.%Y %H:%M").to_string()
}

/// `t` in Kyiv time with seconds.
pub fn kyiv_secs(t: DateTime<Utc>) -> String {
    t.with_timezone(&Kiev)
        .format("%d.%m.%Y %H:%M:%S")
        .to_string()
}

/// A stored timestamp in Kyiv time; the raw text when it cannot be parsed.
pub fn kyiv_str(s: &str) -> String {
    parse_utc(s).map(kyiv).unwrap_or_else(|| s.to_string())
}

/// Seconds as `5 год 07 хв`.
pub fn hours_minutes(secs: i64) -> String {
    let secs = secs.max(0);
    format!("{} год {:02} хв", secs / 3600, (secs % 3600) / 60)
}

/// Ukrainian plural: `plural(n, "день", "дні", "днів")`.
pub fn plural<'a>(n: i64, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    let n = n.unsigned_abs();
    let (m10, m100) = (n % 10, n % 100);
    if m10 == 1 && m100 != 11 {
        one
    } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
        few
    } else {
        many
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esc_neutralises_markup_and_attribute_breakouts() {
        let hostile = "<script>alert(1)</script>\"' onmouseover=x `&";
        let e = esc(hostile);
        assert!(!e.contains('<') && !e.contains('>') && !e.contains('"') && !e.contains('\''));
        assert!(!e.contains('`') && !e.contains('='));
        assert_eq!(esc("a&b"), "a&amp;b");
        assert_eq!(esc("Іван"), "Іван");
    }

    #[test]
    fn esc_replaces_control_characters_but_keeps_tab_and_newline() {
        assert_eq!(esc("a\u{0}b"), "a\u{FFFD}b", "NUL");
        assert_eq!(
            esc("a\u{1b}[31mb"),
            "a\u{FFFD}[31mb",
            "ESC of a terminal sequence"
        );
        assert_eq!(esc("a\rb"), "a\u{FFFD}b", "carriage return");
        assert_eq!(esc("a\u{7f}b"), "a\u{FFFD}b", "DEL");
        assert_eq!(esc("a\nb"), "a\nb", "newline kept");
        assert_eq!(esc("a\tb"), "a\tb", "tab kept");
    }

    #[test]
    fn money_groups_thousands() {
        assert_eq!(money(1_234_567), "12\u{a0}345,67\u{a0}грн");
        assert_eq!(money(5), "0,05\u{a0}грн");
        assert_eq!(money(-100), "−1,00\u{a0}грн");
    }

    /// Edges of the money format: zero is not negative, kopecks under a hryvnia, the
    /// first hundred, and no group separator in front of a 3- or 6-digit whole part.
    #[test]
    fn money_edges() {
        let nb = '\u{a0}';
        for (kop, want) in [
            (0, format!("0,00{nb}грн")),
            (1, format!("0,01{nb}грн")),
            (-1, format!("−0,01{nb}грн")),
            (99, format!("0,99{nb}грн")),
            (-99, format!("−0,99{nb}грн")),
            (100, format!("1,00{nb}грн")),
            (-100, format!("−1,00{nb}грн")),
            (10_000, format!("100,00{nb}грн")),
            (99_999, format!("999,99{nb}грн")),
            (100_000, format!("1{nb}000,00{nb}грн")),
            (-123_456_789, format!("−1{nb}234{nb}567,89{nb}грн")),
            (100_000_000, format!("1{nb}000{nb}000,00{nb}грн")),
            (12_345_600, format!("123{nb}456,00{nb}грн")),
        ] {
            assert_eq!(money(kop), want, "{kop}");
        }
    }

    #[test]
    fn plural_forms() {
        assert_eq!(plural(1, "день", "дні", "днів"), "день");
        assert_eq!(plural(3, "день", "дні", "днів"), "дні");
        assert_eq!(plural(11, "день", "дні", "днів"), "днів");
        assert_eq!(plural(22, "день", "дні", "днів"), "дні");
    }
}

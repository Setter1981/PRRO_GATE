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
///
/// Layout: a dark sidebar on the left (sections, sign-out, version) and the content on the
/// right; under 900px the sidebar becomes a bar on top. The sign-in and refusal pages have no
/// sidebar (`body.bare`). Buttons: filled = the primary action of a group (no class),
/// `secondary` (outline), `danger` (red outline: deleting, irreversible), `link`.
pub const CSS: &str = r#"
:root{--bg:#f3f5f8;--card:#fff;--text:#1b2230;--muted:#5d6678;--line:#e0e4eb;--line-strong:#c8ced8;
--thead:#f7f8fa;--row-hover:#f8fafd;
--ok:#16794a;--ok-bg:#e3f5ea;--warn:#8a5a00;--warn-bg:#fff3d6;--bad:#a61b1b;--bad-bg:#fde5e5;
--info:#1f4fa3;--info-bg:#e5eeff;--accent:#2457c5;--accent-hover:#1c4aab;--accent-soft:#e8eefb;
--on-accent:#fff;--side-bg:#1e2533;--side-text:#c7cedb;--side-muted:#8a95a8;--side-hover:#283144;
--side-on:#2c3850;--side-mark:#7ea2ff;
--s1:4px;--s2:8px;--s3:12px;--s4:16px;--s5:24px;--s6:32px;--radius:10px}
@media (prefers-color-scheme:dark){:root{--bg:#14171d;--card:#1d222b;--text:#e8ebf1;--muted:#9aa3b5;
--line:#2f3642;--line-strong:#3d4553;--thead:#222833;--row-hover:#222833;
--ok:#6fdc9f;--ok-bg:#163526;--warn:#f3c460;--warn-bg:#3a2e12;--bad:#ff8f8f;
--bad-bg:#3d1b1b;--info:#9cbcff;--info-bg:#1b2843;--accent:#7ea2ff;--accent-hover:#9ab7ff;
--accent-soft:#1f2b45;--on-accent:#0d1526;--side-bg:#0e1116;--side-text:#c7cedb;
--side-muted:#7d879a;--side-hover:#1a1f29;--side-on:#222b3b}}
*{box-sizing:border-box}
[hidden]{display:none!important}
body{margin:0;background:var(--bg);color:var(--text);
font:15px/1.45 system-ui,-apple-system,"Segoe UI",Roboto,"Noto Sans","Helvetica Neue",Arial,sans-serif}
a{color:var(--accent)}
body.app{display:grid;grid-template-columns:236px minmax(0,1fr);min-height:100vh}
.side{position:sticky;top:0;height:100vh;overflow-y:auto;background:var(--side-bg);
color:var(--side-text);display:flex;flex-direction:column;padding:var(--s5) var(--s3) var(--s4)}
.side .brand{color:#fff;font-weight:700;font-size:1.05rem;line-height:1.25;padding:0 10px var(--s5)}
.side .brand span{display:block;font-weight:400;font-size:.8rem;color:var(--side-muted);margin-top:2px}
.side-nav{display:flex;flex-direction:column;gap:2px}
.side-nav a{display:block;padding:9px 10px 9px 12px;border-radius:6px;color:var(--side-text);
text-decoration:none;border-left:3px solid transparent}
.side-nav a:hover{background:var(--side-hover);color:#fff}
.side-nav a.on{background:var(--side-on);color:#fff;font-weight:600;border-left-color:var(--side-mark)}
.side-foot{margin-top:auto;padding:var(--s4) 10px 0;border-top:1px solid rgba(255,255,255,.08)}
.side-foot form{margin:0}
.side-foot button.link{color:var(--side-text)}
.side-foot button.link:hover{color:#fff}
.side-foot .foot{margin-top:var(--s2);color:var(--side-muted);font-size:.75rem;overflow-wrap:anywhere}
main.content{min-width:0;width:100%;max-width:1120px;padding:var(--s5) var(--s5) 40px}
.content>*{max-width:760px}
.content>.table-wrap,.content>.reg-head,.content>.split,.content>.toc,.content>.card:has(table),
.content>.card:has(textarea.report){max-width:none}
.content>details.card:not([open]),.content>section.card:has(>details:not([open])){max-width:760px}
.row-form>.break{flex-basis:100%;height:0}
body.bare{display:flex;flex-direction:column;min-height:100vh}
main.bare{flex:1;width:100%;max-width:960px;margin:0 auto;padding:var(--s5) var(--s4)}
body.bare>.foot{text-align:center;padding:var(--s3) var(--s4) var(--s5);color:var(--muted);font-size:.8rem}
.bare-brand{text-align:center;font-weight:700;color:var(--muted);padding-top:10vh}
h1{font-size:1.45rem;line-height:1.25;margin:0 0 var(--s3)}
h2{font-size:1.08rem;line-height:1.3;margin:var(--s5) 0 var(--s2)}
h3{font-size:1rem;margin:var(--s3) 0 var(--s2)}
.reg-head{margin:0 0 var(--s4);border-bottom:1px solid var(--line)}
.reg-name{font-size:1.5rem;font-weight:700;line-height:1.25;margin:0 0 var(--s3)}
p.reg-name{font-size:1.15rem;margin-bottom:var(--s2)}
.reg-name a{color:inherit;text-decoration:none}
.reg-name a:hover{color:var(--accent)}
.tabs{display:flex;flex-wrap:wrap;gap:0 2px;margin-bottom:-1px}
.tabs a{padding:8px 12px;color:var(--muted);text-decoration:none;border-bottom:2px solid transparent;
white-space:nowrap}
.tabs a:hover{color:var(--text)}
.tabs a.on{color:var(--accent);border-bottom-color:var(--accent);font-weight:600}
.toc{display:flex;flex-wrap:wrap;gap:6px;margin:0 0 var(--s4)}
.toc a{padding:5px 12px;border:1px solid var(--line-strong);border-radius:999px;
background:var(--card);text-decoration:none;font-size:.9rem}
.toc a:hover{border-color:var(--accent)}
section.card{scroll-margin-top:var(--s4)}
.content>section.card+section.card{margin-top:var(--s2)}
.card .table-wrap{margin:var(--s2) 0;box-shadow:none}
.card h3{margin:var(--s4) 0 var(--s2);font-size:.95rem}
details.card>summary,details.fold>summary{list-style:none;display:flex;flex-wrap:wrap;
align-items:baseline;gap:var(--s1) var(--s3);color:var(--text);font-weight:400}
details.card>summary::-webkit-details-marker,details.fold>summary::-webkit-details-marker{display:none}
details.card>summary::before,details.fold>summary::before{content:"\25B8";color:var(--muted);
width:1em}
details.card[open]>summary::before,details.fold[open]>summary::before{content:"\25BE"}
details.card>summary>h2,details.card>summary>h3{margin:0;font-size:1.02rem}
details.card>summary .now{color:var(--muted);font-size:.9rem}
details.card[open]>summary{margin-bottom:var(--s3)}
section.card>details>summary{list-style:none;display:flex;flex-wrap:wrap;align-items:baseline;
gap:var(--s1) var(--s3);color:var(--text);font-weight:400}
section.card>details>summary::-webkit-details-marker{display:none}
section.card>details>summary::before{content:"\25B8";color:var(--muted);width:1em}
section.card>details[open]>summary::before{content:"\25BE"}
section.card>details>summary>h2{margin:0;font-size:1.02rem}
section.card>details>summary .now{color:var(--muted);font-size:.9rem}
details.fold{margin:0 0 var(--s3)}
details.fold>summary{font-size:.9rem;color:var(--accent)}
table.edit-rows td{vertical-align:bottom}
table.edit-rows td form{margin:0}
.split{display:grid;grid-template-columns:minmax(190px,220px) minmax(0,1fr);gap:var(--s4);
align-items:start;margin-top:var(--s4)}
.split>.side-list{position:sticky;top:var(--s4);padding:var(--s2) var(--s4)}
.side-list ul{list-style:none;margin:0;padding:0}
.side-list li{display:flex;align-items:center;justify-content:space-between;gap:var(--s2);
padding:var(--s2) 0;border-bottom:1px solid var(--line)}
.side-list li:last-child{border-bottom:none}
.side-list a{text-decoration:none;line-height:1.3}
.side-list a .small{display:block}
.split-main>h2:first-child{margin-top:0}
td.mark .row-form{margin-top:var(--s1)}
td.when{white-space:nowrap}
.back{margin:0 0 var(--s3);font-size:.9rem}
.back a{text-decoration:none}
.content>form{margin-bottom:var(--s4)}
table.regs .reg-link{font-weight:700;text-decoration:none;white-space:nowrap}
table.regs .reg-link:hover{text-decoration:underline}
.grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(340px,1fr));gap:var(--s4)}
.card{background:var(--card);border:1px solid var(--line);border-radius:var(--radius);
padding:var(--s3) var(--s4);box-shadow:0 1px 2px rgba(16,24,40,.04);min-width:0}
.card+.card,.card+form,.table-wrap+.card,.card+.table-wrap{margin-top:var(--s2)}
.grid>.card+.card{margin-top:0}
.card>:first-child{margin-top:0}.card>:last-child{margin-bottom:0}
.card h2{margin:0 0 var(--s2);font-size:1.05rem}
.card h2+form,.card h3:first-child{margin-top:0}
.sub{color:var(--muted);font-size:.9rem;margin:0 0 var(--s2)}
dl{display:grid;grid-template-columns:minmax(8rem,max-content) minmax(0,1fr);gap:4px var(--s4);margin:0}
dt{color:var(--muted)}dd{margin:0;min-width:0;overflow-wrap:anywhere}
.badge{display:inline-block;padding:1px 9px;border-radius:999px;font-size:.85rem;font-weight:600;
border:1px solid currentColor;line-height:1.5;white-space:nowrap}
.ok{color:var(--ok);background:var(--ok-bg)}.warn{color:var(--warn);background:var(--warn-bg)}
.bad{color:var(--bad);background:var(--bad-bg)}.info{color:var(--info);background:var(--info-bg)}
.neutral{color:var(--muted)}
ul.attn{margin:var(--s2) 0 0;padding-left:1.1rem}ul.attn li{margin:3px 0}
.banner{border-radius:var(--radius);padding:var(--s2) var(--s4);margin:0 0 var(--s3);
border:1px solid currentColor}
.banner form{display:flex;flex-wrap:wrap;gap:var(--s2);align-items:end;margin-top:var(--s2);
color:var(--text)}
.empty{background:var(--card);border:1px dashed var(--line-strong);border-radius:var(--radius);
padding:var(--s2) var(--s4);color:var(--muted);margin:0}
label{display:block;font-size:.85rem;color:var(--muted);margin-bottom:3px}
label:has(>input[type=checkbox]),label:has(>input[type=radio]){display:flex;align-items:center;
gap:6px;color:var(--text);font-size:.95rem;margin:0}
input,select,textarea{font:inherit;font-size:.95rem;padding:6px 10px;min-height:36px;
border:1px solid var(--line-strong);border-radius:6px;background:var(--card);color:var(--text)}
input{width:10rem}
select{max-width:100%}
textarea{width:100%;max-width:40rem}
input:focus,select:focus,textarea:focus{outline:2px solid var(--accent-soft);border-color:var(--accent)}
input[type=checkbox],input[type=radio]{width:auto;min-height:0;margin:0;accent-color:var(--accent)}
input[type=file]{width:100%;padding:5px}
button,.btn{display:inline-block;font:inherit;font-size:.95rem;font-weight:600;line-height:1.25;
padding:8px 16px;min-height:36px;border-radius:6px;border:1px solid var(--accent);
background:var(--accent);color:var(--on-accent);cursor:pointer;text-decoration:none;text-align:center}
button:hover,.btn:hover{background:var(--accent-hover);border-color:var(--accent-hover)}
button.secondary,.btn.secondary{background:var(--card);color:var(--accent);border-color:var(--line-strong)}
button.secondary:hover,.btn.secondary:hover{background:var(--accent-soft);border-color:var(--accent)}
button.danger{background:var(--card);color:var(--bad);border-color:var(--bad)}
button.danger:hover{background:var(--bad-bg)}
button.link{background:none;border:none;color:var(--accent);padding:0;min-height:0;font-weight:400}
button:disabled{opacity:.5;cursor:not-allowed}
:focus-visible{outline:2px solid var(--accent);outline-offset:2px}
.table-wrap{overflow-x:auto;background:var(--card);border:1px solid var(--line);border-radius:var(--radius)}
table{border-collapse:collapse;width:100%;font-size:.92rem}
th,td{text-align:left;padding:6px 10px;border-bottom:1px solid var(--line);vertical-align:top;
overflow-wrap:break-word}
thead th{background:var(--thead);color:var(--muted);font-weight:600;font-size:.82rem}
tbody tr:last-child>td,tbody tr:last-child>th{border-bottom:none}
tbody tr:hover>td{background:var(--row-hover)}
td.num,th.num{text-align:right;white-space:nowrap}
td.mono{word-break:normal;overflow-wrap:break-word}
td input:not([type=checkbox]):not([type=radio]){width:100%;min-width:6rem}
td .row-form input:not([type=checkbox]):not([type=radio]){width:8rem;min-width:0}
table.lines th,table.lines td{padding:6px}
table.lines td input[name]{min-width:0;width:5rem}
table.lines td input[name^=name_]{width:100%;min-width:8rem}
table.lines td input[name^=code_]{width:4.5rem}
table.lines td input[name^=qty_]{width:4rem}
table.lines td input[name^=uktzed_]{width:6.5rem}
table.lines td input[name^=barcode_],table.lines td input[name^=stamps_]{width:7.5rem}
table.lines select{width:9rem}
.pager{display:flex;flex-wrap:wrap;gap:var(--s2) var(--s4);margin:var(--s3) 0}
.login{max-width:380px;margin:var(--s3) auto 0}
.login form{display:grid;gap:var(--s3)}
.login input{width:100%}
.stack{display:grid;gap:var(--s3);max-width:420px}.stack input,.stack select{width:100%}
.err{color:var(--bad)}
.more{display:inline-block;margin-top:var(--s2)}
.mono{font-family:ui-monospace,SFMono-Regular,Consolas,monospace;font-size:.87rem;word-break:break-all}
.small{font-size:.85rem;color:var(--muted)}
.row-form{display:flex;flex-wrap:wrap;gap:var(--s3);align-items:end}.row-form .wide{flex-basis:100%}
.row-form+.row-form{margin-top:var(--s3)}
fieldset{border:1px solid var(--line);border-radius:8px;padding:var(--s2) var(--s3);margin:0}
legend{font-size:.85rem;color:var(--muted);padding:0 4px}
details>summary{cursor:pointer;color:var(--accent);font-weight:600}
details[open]>summary{margin-bottom:var(--s3)}
pre{overflow-x:auto;white-space:pre-wrap}
textarea.report{display:block;width:100%;max-width:none;min-height:26rem;margin-top:10px;padding:10px;
font-family:ui-monospace,SFMono-Regular,Consolas,monospace;font-size:.85rem;line-height:1.4;
white-space:pre;overflow:auto;background:var(--card);color:var(--text);
border:1px solid var(--line);border-radius:8px}
@media (max-width:900px){
body.app{display:block}
.side{position:static;height:auto;flex-direction:row;flex-wrap:wrap;align-items:center;
gap:var(--s2) var(--s3);padding:var(--s2) var(--s3)}
.side .brand{padding:0 var(--s2) 0 4px;font-size:.95rem}
.side .brand span{display:none}
.side-nav{flex-direction:row;flex-wrap:wrap;gap:2px}
.side-nav a{padding:6px 10px;border-left:none;border-bottom:2px solid transparent}
.side-nav a.on{border-bottom-color:var(--side-mark)}
.side-foot{margin:0 0 0 auto;padding:0;border:none;display:flex;align-items:center;gap:var(--s3)}
.side-foot .foot{margin:0}
main.content{padding:var(--s4)}
h2{margin-top:var(--s5)}
}
@media (max-width:1100px){.split{grid-template-columns:minmax(0,1fr)}.split>.side-list{position:static}}
/* The registers list (overview): one line per register, nothing wraps; the details are in the
   cells' title; a narrow window scrolls the table sideways (.table-wrap). Every column is as
   wide as its content; the business column takes the rest. Only this page's content area may
   grow past 1120px (its other blocks keep their own limits). */
main.content:has(table.regs){max-width:1500px}
table.regs{font-size:.82rem}
table.regs th,table.regs td{width:1%;white-space:nowrap;vertical-align:middle;padding:5px 4px}
table.regs td.org{width:100%;max-width:0;min-width:8rem;overflow:hidden;text-overflow:ellipsis}
table.regs thead th{font-size:.75rem}
table.regs .badge{white-space:nowrap;font-size:.75rem;padding:0 4px}
table.regs .mono{font-size:.78rem}
table.regs a.badge{text-decoration:none}
table.regs a.badge:hover{text-decoration:underline}
/* The register card's facts: a long badge (the month with a lifted limit's note) wraps inside
   the card; one line it is the same pill. */
.reg-head+section.card>dl>dd>.badge{white-space:normal;border-radius:var(--radius)}
/* ── «Нова каса»: three screens (admin_ui/new_register.rs) ── */
.flow{max-width:720px}
.flow>*+*{margin-top:var(--s3)}
ol.flow-steps{display:flex;gap:var(--s2);list-style:none;margin:0 0 var(--s5);padding:0}
ol.flow-steps li{flex:1 1 0;min-width:0}
ol.flow-steps li>a,ol.flow-steps li>span{display:block;padding:var(--s2) 2px 0;border-top:3px solid var(--line);
color:var(--muted);text-decoration:none;font-size:.9rem;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
ol.flow-steps li>a{color:var(--accent);border-top-color:var(--accent-soft)}
ol.flow-steps li>a:hover{border-top-color:var(--accent)}
ol.flow-steps li.on>span{color:var(--text);font-weight:600;border-top-color:var(--accent)}
ol.flow-steps b{display:inline-block;min-width:1.3em}
.flow-form{display:grid;gap:var(--s3)}
.flow-form h2,.flow-form h3,.flow-form p{margin:0}
.flow-form .field input:not([type=checkbox]):not([type=radio]),.flow-form .field select{width:100%;max-width:440px}
.flow-form fieldset{display:grid;gap:var(--s2)}
.flow-form .field.missing>label,.flow-form .field.missing>legend{color:var(--bad);font-weight:600}
.flow-form .field.missing input,.flow-form .field.missing select,.flow-form fieldset.missing{border-color:var(--bad)}
.flow-actions{display:flex;flex-wrap:wrap;gap:var(--s3) var(--s4);align-items:center}
.flow-key{padding:var(--s2) var(--s3);background:var(--card);border:1px solid var(--line);border-radius:8px}
details.flow-prep{background:var(--card);border:1px solid var(--line);border-radius:var(--radius);padding:var(--s3) var(--s4)}
details.flow-prep[open]>summary{margin-bottom:var(--s2)}
ol.flow-list{margin:0;padding-left:1.3rem}ol.flow-list li{margin:4px 0}
.flow-problems ul{margin:var(--s2) 0 0;padding-left:1.1rem}
.flow-choices{display:grid;gap:var(--s2)}
label.flow-choice,.flow-choice.off{display:flex;gap:var(--s3);align-items:flex-start;padding:var(--s3);margin:0;
border:1px solid var(--line-strong);border-radius:8px;font-size:.95rem;color:var(--text)}
label.flow-choice{cursor:pointer}
label.flow-choice:hover{border-color:var(--accent);background:var(--row-hover)}
label.flow-choice input{margin-top:4px}
.flow-choice .small{display:block}
.flow-choice.off{border-style:dashed;border-color:var(--line);color:var(--muted)}
form.flow-search{display:flex;flex-wrap:wrap;gap:var(--s2) var(--s3);align-items:end}
form.flow-search input{width:18rem;max-width:100%}
details.flow-more>summary{margin:var(--s1) 0}
details.flow-old{margin-top:var(--s6)}
.flow-note{margin:0 0 0 1.6rem;padding:4px 10px;border-radius:6px;font-size:.85rem}
/* ── end of «Нова каса» ── */
"#;

/// The sidebar's sections: a signed-in page names the one it belongs to, and that one is
/// marked. A register's own pages, and the overview, are [`Section::Registers`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Registers,
    NewRegister,
    Gateway,
    Problems,
    Diagnostics,
    Pin,
}

/// The sidebar, top to bottom: section, link, caption.
const SECTIONS: [(Section, &str, &str); 6] = [
    (Section::Registers, "/", "Каси"),
    (Section::NewRegister, "/nova-kasa", "Нова каса"),
    (Section::Gateway, "/shliuz", "Шлюз"),
    (Section::Problems, "/problemy", "Журнал проблем"),
    (Section::Diagnostics, "/diahnostyka", "Діагностика"),
    (Section::Pin, "/pin", "Змінити PIN"),
];

/// The marking of the current link (of the sidebar or of a register's tab row).
const CURRENT: &str = " class=\"on\" aria-current=\"page\"";

/// A register's own pages, as its tab row lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisterTab {
    Overview,
    Console,
    Ledger,
    Period,
    Cashiers,
    Settings,
    Maintenance,
}

/// The tab row of a register, left to right: tab, path under `/kasa/<fn>`, caption.
const REGISTER_TABS: [(RegisterTab, &str, &str); 7] = [
    (RegisterTab::Overview, "", "Огляд"),
    (RegisterTab::Console, "/konsol", "Каса-консоль"),
    (RegisterTab::Ledger, "/zminy", "Зміни та чеки"),
    (RegisterTab::Period, "/zvit", "Звіт за період"),
    (RegisterTab::Cashiers, "/kasyr", "Касири та ключі"),
    (RegisterTab::Settings, "/nalashtuvannia", "Налаштування"),
    (
        RegisterTab::Maintenance,
        "/obsluhovuvannia",
        "Обслуговування",
    ),
];

/// The head of a register's page: the register's name and the ONE tab row of its pages, the
/// page's own tab marked, then "Діагностика" (the gateway-wide report, at this register).
/// On the register's overview the name is the page's heading; elsewhere it links back to it.
pub fn register_head(fiscal_number: &str, current: RegisterTab) -> String {
    let f = esc(fiscal_number);
    let mut out = String::from("<div class=\"reg-head\">");
    if current == RegisterTab::Overview {
        out.push_str(&format!("<h1 class=\"reg-name\">Каса {f}</h1>"));
    } else {
        out.push_str(&format!(
            "<p class=\"reg-name\"><a href=\"/kasa/{f}\">Каса {f}</a></p>"
        ));
    }
    out.push_str("<nav class=\"tabs\" aria-label=\"Сторінки каси\">");
    for (tab, path, caption) in REGISTER_TABS {
        let on = if tab == current { CURRENT } else { "" };
        out.push_str(&format!("<a href=\"/kasa/{f}{path}\"{on}>{caption}</a>"));
    }
    out.push_str(&format!(
        "<a href=\"/diahnostyka#kasa-{f}\">Діагностика</a></nav></div>"
    ));
    out
}

/// The sidebar of a signed-in page: the brand, the sections with `section` marked, the
/// sign-out form and the program version (`version` already escaped).
fn sidebar(section: Section, csrf: &str, version: &str) -> String {
    let mut out = String::from(
        "<aside class=\"side\"><div class=\"brand\">ПРРО шлюз<span>адміністрування</span></div>\
         <nav class=\"side-nav\" aria-label=\"Розділи\">",
    );
    for (s, href, caption) in SECTIONS {
        let on = if s == section { CURRENT } else { "" };
        out.push_str(&format!("<a href=\"{href}\"{on}>{caption}</a>"));
    }
    out.push_str(&format!(
        "</nav><div class=\"side-foot\"><form method=\"post\" action=\"/logout\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <button class=\"link\" type=\"submit\">Вийти</button></form>\
         <footer class=\"foot\">{version}</footer></div></aside>",
        esc(csrf)
    ));
    out
}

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
/// `nav_csrf` = `Some(token)` for a signed-in page (the sidebar with the sections and the
/// sign-out form, the "Каси" section marked), `None` for the sign-in page (no sidebar).
/// `refresh` adds a meta refresh: after so many seconds the browser asks for that address of ours.
pub fn page(
    title: &str,
    nav_csrf: Option<&str>,
    refresh: Option<(u32, &str)>,
    body_html: &str,
) -> String {
    page_in(Section::Registers, title, nav_csrf, refresh, body_html)
}

/// [`page`] with `section` marked in the sidebar (a signed-in page only).
pub fn page_in(
    section: Section,
    title: &str,
    nav_csrf: Option<&str>,
    refresh: Option<(u32, &str)>,
    body_html: &str,
) -> String {
    let refresh = refresh
        .map(|(secs, address)| {
            let address = esc(address);
            format!("<meta http-equiv=\"refresh\" content=\"{secs};url={address}\">")
        })
        .unwrap_or_default();
    let version = esc(&program_version());
    let frame = match nav_csrf {
        Some(csrf) => format!(
            "<body class=\"app\">{}<main class=\"content\">{body_html}</main></body>",
            sidebar(section, csrf, &version)
        ),
        None => format!(
            "<body class=\"bare\"><div class=\"bare-brand\">ПРРО шлюз · адміністрування</div>\
             <main class=\"bare\">{body_html}</main>\
             <footer class=\"foot\">{version}</footer></body>"
        ),
    };
    format!(
        "<!doctype html><html lang=\"uk\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         {refresh}<title>{} — ПРРО шлюз</title>\
         <link rel=\"stylesheet\" href=\"/static/app.css\"></head>{frame}</html>",
        esc(title),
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

    /// Each section marks its own sidebar link — that one only — and the sign-out form and
    /// the version are in the sidebar; [`page`] marks "Каси".
    #[test]
    fn the_sidebar_marks_the_pages_section_only() {
        for (section, href, _) in SECTIONS {
            let p = page_in(section, "T", Some("tok"), None, "<p>x</p>");
            assert_eq!(p.matches("aria-current=").count(), 1, "{section:?}: {p}");
            assert_eq!(p.matches(" class=\"on\"").count(), 1, "{section:?}: {p}");
            assert!(
                p.contains(&format!("<a href=\"{href}\"{CURRENT}>")),
                "{section:?}: {p}"
            );
            for (_, other, caption) in SECTIONS {
                assert!(p.contains(&format!("href=\"{other}\"")), "{other}: {p}");
                assert!(p.contains(&format!(">{caption}</a>")), "{caption}: {p}");
            }
        }
        let p = page("T", Some("t<k"), None, "<p>x</p>");
        assert!(
            p.contains(&format!("<a href=\"/\"{CURRENT}>Каси</a>")),
            "{p}"
        );
        assert!(
            p.contains("<form method=\"post\" action=\"/logout\">"),
            "{p}"
        );
        assert!(p.contains("name=\"csrf\" value=\"t&lt;k\""), "escaped: {p}");
        let side = &p[p.find("<aside").unwrap()..p.find("</aside>").unwrap()];
        assert!(side.contains("<footer class=\"foot\">prro "), "{side}");
        assert!(
            p.contains("<main class=\"content\"><p>x</p></main>"),
            "the content beside the sidebar: {p}"
        );
    }

    /// A register's tab row: every page of the register (and its diagnostics) is a tab; the
    /// current one is marked — that one only; on the overview the name is the heading, on
    /// the other pages a link back to it. The number is escaped.
    #[test]
    fn the_register_head_marks_the_current_tab_only() {
        for (tab, path, caption) in REGISTER_TABS {
            let h = register_head("4000000001", tab);
            assert_eq!(h.matches("aria-current=").count(), 1, "{tab:?}: {h}");
            assert!(
                h.contains(&format!(
                    "<a href=\"/kasa/4000000001{path}\"{CURRENT}>{caption}</a>"
                )),
                "{tab:?}: {h}"
            );
            for (_, other, caption) in REGISTER_TABS {
                assert!(
                    h.contains(&format!("href=\"/kasa/4000000001{other}\"")),
                    "{other}: {h}"
                );
                assert!(h.contains(&format!(">{caption}</a>")), "{caption}: {h}");
            }
            assert!(
                h.contains("<a href=\"/diahnostyka#kasa-4000000001\">Діагностика</a></nav>"),
                "{h}"
            );
            let heading = tab == RegisterTab::Overview;
            assert_eq!(
                h.contains("<h1 class=\"reg-name\">Каса 4000000001</h1>"),
                heading,
                "{tab:?}: {h}"
            );
            assert_eq!(
                h.contains(
                    "<p class=\"reg-name\"><a href=\"/kasa/4000000001\">Каса 4000000001</a></p>"
                ),
                !heading,
                "{tab:?}: {h}"
            );
        }
        let h = register_head("<x\"", RegisterTab::Console);
        assert!(!h.contains("<x") && h.contains("&lt;x&quot;"), "{h}");
    }

    /// The sign-in page: no sidebar, no section, no sign-out — the version under the content.
    #[test]
    fn a_page_without_a_session_has_no_sidebar() {
        for p in [
            page("Вхід", None, None, "<p>x</p>"),
            page_in(Section::Gateway, "Вхід", None, Some((5, "/x")), "<p>x</p>"),
        ] {
            for absent in [
                "<aside",
                "aria-current",
                "/logout",
                "side-nav",
                "/nova-kasa",
            ] {
                assert!(!p.contains(absent), "{absent}: {p}");
            }
            assert!(
                p.contains("<main class=\"bare\"><p>x</p></main><footer class=\"foot\">prro "),
                "{p}"
            );
        }
        assert!(page_in(Section::Gateway, "T", None, Some((5, "/x")), "")
            .contains("<meta http-equiv=\"refresh\" content=\"5;url=/x\">"));
    }

    #[test]
    fn plural_forms() {
        assert_eq!(plural(1, "день", "дні", "днів"), "день");
        assert_eq!(plural(3, "день", "дні", "днів"), "дні");
        assert_eq!(plural(11, "день", "дні", "днів"), "днів");
        assert_eq!(plural(22, "день", "дні", "днів"), "дні");
    }
}

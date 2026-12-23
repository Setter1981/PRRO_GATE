//! The overview — the page the owner reads every morning to answer, in one look: are all PCs
//! alive; on which build; did anything break; do the gateway's results match the reference
//! program; which registers need attention. Plain tables, in this order:
//!
//! 1. the status strip: PCs on air / silent / stopped normally / never pulsed, PCs whose
//!    reports stalled, undelivered alerts (linked to «Сповіщення»);
//! 2. the PCs: name, pulse age, last-report age, build and target, each companion (state,
//!    build, heartbeat age — the recorder inside the cashier's program reads "program closed"
//!    while it is closed), clock, health (as of its report when that is old; red on a
//!    mismatch today or yesterday), the gateway's updates (on or off, the channel, only by the
//!    button; the release that waits; the last installation), registers working / all, shifts
//!    compared equal / different;
//! 3. today and yesterday per PC (the shops' day): documents by type in a final state, how many
//!    not, refusals and the tax service's error codes;
//! 4. the comparison with the reference program ([`crate::reports::companion_day`], the same
//!    figures as the reports);
//! 5. the registers needing attention (a register that never worked is one collapsed line; one
//!    missing from its installation's newest report is shown so; a fiscal number reported by
//!    two installations is flagged);
//! 6. the problems needing action (new or regressed, log warnings as one line) and the
//!    crashes of the last 24 hours.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use sqlx::Row;

use crate::health::CLOCK_YELLOW_MS;
use crate::reports::{self, codes_words, top_reasons, Comparison, Mismatch, Pc, Reg};
use crate::silence::{reports_stalled, Link};
use crate::state::AppState;
use crate::store::is_log_warning;
use crate::util::{day_before, parse_ts, ts};
use crate::web::{badge, esc, link, opt, seg, table, when};

/// `3 хв тому`, `—` for none.
fn age(now: DateTime<Utc>, t: Option<DateTime<Utc>>) -> String {
    match t {
        Some(t) => format!("{} тому", reports::duration_words((now - t).num_seconds())),
        None => "—".into(),
    }
}

fn flag(n: u64, class: &str) -> String {
    if n > 0 {
        format!("<span class=\"b {class}\">{n}</span>")
    } else {
        n.to_string()
    }
}

fn link_badge(l: Link) -> &'static str {
    match l {
        Link::NoPulses => "<span class=\"b n\">пульсів не було</span>",
        Link::StoppedNormally => "<span class=\"b n\">зупинено штатно</span>",
        Link::OnAir => "<span class=\"b g\">на зв'язку</span>",
        Link::Silent => "<span class=\"b r\">мовчить</span>",
    }
}

fn level(h: &str) -> u8 {
    match h {
        "red" => 3,
        "yellow" => 2,
        "green" => 1,
        _ => 0,
    }
}

/// One PC's day: its comparison and its mismatches.
struct Day {
    comparison: Comparison,
    mismatches: Vec<Mismatch>,
}

pub async fn body(st: &AppState) -> sqlx::Result<String> {
    let now = st.now();
    let mut conn = st.pool.acquire().await?;
    let silent_after = Duration::minutes(st.cfg.silence.silent_after_minutes);
    let limit = st.stalled_limit();
    let today = st.local_day(now);
    let yesterday = day_before(&today).unwrap_or_else(|| today.clone());
    let days: [(&str, &str); 2] = [(&today, "сьогодні"), (&yesterday, "учора")];
    let pcs = reports::pcs(&mut conn).await?;
    let regs = reports::regs(&mut conn).await?;
    let names: BTreeMap<String, String> =
        pcs.iter().map(|p| (p.id.clone(), p.name.clone())).collect();
    let mut figures: BTreeMap<(String, String), Day> = BTreeMap::new();
    for pc in &pcs {
        for (d, _) in days {
            let c = reports::companion_day(&mut conn, &pc.id, d).await?;
            figures.insert(
                (pc.id.clone(), d.to_string()),
                Day {
                    comparison: reports::comparison(&c),
                    mismatches: reports::mismatches(&c),
                },
            );
        }
    }
    let mut b = String::new();

    // 1. The status strip.
    let (mut on_air, mut silent, mut stopped, mut never, mut stalled) = (0u64, 0u64, 0, 0, 0u64);
    for pc in &pcs {
        let l = pc.link(now, silent_after);
        match l {
            Link::OnAir => on_air += 1,
            Link::Silent => silent += 1,
            Link::StoppedNormally => stopped += 1,
            Link::NoPulses => never += 1,
        }
        if reports_stalled(l, pc.last_report, pc.first_seen, now, limit) {
            stalled += 1;
        }
    }
    let week = ts(now - Duration::days(7));
    let pending: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM alerts_log WHERE status = 'pending'")
            .fetch_one(&mut *conn)
            .await?;
    let expired: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM alerts_log WHERE status = 'expired' AND created_at >= ?",
    )
    .bind(&week)
    .fetch_one(&mut *conn)
    .await?;
    let undelivered = pending + expired;
    let undelivered_cell = format!(
        "<a href=\"{}/alerts\">{}</a>{}",
        esc(&st.cfg.base_path),
        flag(undelivered.max(0) as u64, "y"),
        if undelivered > 0 {
            format!(" (очікують {pending}, прострочено за 7 днів {expired})")
        } else {
            String::new()
        }
    );
    b.push_str(&table(
        &[
            "ПК на зв'язку",
            "Мовчать",
            "Зупинено штатно",
            "Пульсів не було",
            "Звіти не надходять",
            "Недоставлені сповіщення",
        ],
        &[vec![
            on_air.to_string(),
            flag(silent, "r"),
            stopped.to_string(),
            never.to_string(),
            flag(stalled, "y"),
            undelivered_cell,
        ]],
    ));
    if !st.cfg.telegram.enabled() {
        b.push_str(
            "<p class=\"err\">Telegram не налаштовано: сповіщення чекають і видні на сторінці \
             «Сповіщення».</p>",
        );
    }

    // 2. The PCs.
    b.push_str("<h2>ПК</h2>");
    let mut rows = Vec::new();
    for pc in &pcs {
        let l = pc.link(now, silent_after);
        let is_stalled = reports_stalled(l, pc.last_report, pc.first_seen, now, limit);
        let comps = sqlx::query(
            "SELECT component, version, state, updated_at, received_at FROM companions \
             WHERE install_id = ? ORDER BY component",
        )
        .bind(&pc.id)
        .fetch_all(&mut *conn)
        .await?;
        let comps: Vec<String> = comps
            .iter()
            .map(|r| {
                let component: String = r.get(0);
                let version: Option<String> = r.get(1);
                let state: String = r.get(2);
                let updated: Option<String> = r.get(3);
                let received: String = r.get(4);
                let current = pc
                    .latest_report_at
                    .as_deref()
                    .is_none_or(|l| received.as_str() >= l);
                if !current {
                    return format!(
                        "{}: <span class=\"b n\">не в останньому звіті</span> (востаннє {})",
                        esc(&component),
                        when(st, &Some(received))
                    );
                }
                let class = match state.as_str() {
                    "alive" => "g",
                    "stale" if component.contains("tee") => "n",
                    _ => "y",
                };
                format!(
                    "{}: <span class=\"b {class}\">{}</span> · {} · {}",
                    esc(&component),
                    reports::companion_state_words(&component, &state),
                    opt(&version),
                    age(now, updated.as_deref().and_then(parse_ts))
                )
            })
            .collect();
        let clock = match (pc.clock_skew_ms, pc.pulse_clock_skew_ms) {
            (Some(ms), _) => Some((ms, "за податковою")),
            (None, Some(ms)) => Some((ms, "за пульсом")),
            _ => None,
        };
        let clock = match clock {
            Some((ms, src)) => {
                let words = esc(&crate::health::clock_words(ms));
                if ms.unsigned_abs() > CLOCK_YELLOW_MS {
                    format!("<span class=\"b y\">{words}</span> ({src})")
                } else {
                    format!("{words} ({src})")
                }
            }
            None => "—".into(),
        };
        rows.push(vec![
            format!(
                "{}<br><span class=\"m\">{}</span>",
                link(st, &format!("/install/{}", seg(&pc.id)), &pc.name),
                esc(&crate::names::short_id(&pc.id))
            ),
            format!("{} {}", link_badge(l), age(now, pc.pulse_at)),
            format!(
                "{}{}",
                if is_stalled {
                    format!(
                        "{} <span class=\"b y\">звіти не надходять</span>",
                        age(now, pc.last_report)
                    )
                } else {
                    age(now, pc.last_report)
                },
                // Reports this collector refused for themselves, set aside on the PC.
                if pc.reports_set_aside > 0 {
                    format!(
                        " <span class=\"b y\">відкладено звітів: {}</span>",
                        pc.reports_set_aside
                    )
                } else {
                    String::new()
                }
            ),
            crate::web::build_cell(&pc.build.clone().or(pc.version.clone()), &pc.target),
            if comps.is_empty() {
                "—".into()
            } else {
                comps.join("<br>")
            },
            clock,
            pc_health(st, pc, now, limit, is_stalled, &figures, &days),
            updates_cell(pc),
            pc.updates
                .as_ref()
                .map(|u| crate::channel::waiting_cell(st, u))
                .unwrap_or_else(|| "—".into()),
            pc.updates
                .as_ref()
                .map(|u| crate::channel::last_install_cell(st, u))
                .unwrap_or_else(|| "—".into()),
            registers_cell(pc, &regs),
            shifts_cell(pc, &figures, &days),
        ]);
    }
    b.push_str(&table(
        &[
            "ПК",
            "Пульс",
            "Останній звіт",
            "Збірка",
            "Супутні",
            "Годинник",
            "Стан",
            "Оновлення",
            "Чекає на встановлення",
            "Останнє встановлення",
            "Каси: працюють / усього",
            "Зміни: однакові / різні",
        ],
        &rows,
    ));

    // 3. Today and yesterday.
    b.push_str("<h2>Сьогодні й учора</h2>");
    let mut rows = Vec::new();
    for pc in &pcs {
        for (d, words) in days {
            let docs = reports::day_docs(&mut conn, &pc.id, d).await?;
            let refusals = reports::day_codes(&mut conn, &pc.id, d, "refusal").await?;
            let tax = reports::day_codes(&mut conn, &pc.id, d, "tax_service").await?;
            let mut final_by: BTreeMap<&str, (i64, Vec<String>)> = BTreeMap::new();
            let mut not_final: BTreeMap<&str, i64> = BTreeMap::new();
            for (t, s, n) in &docs {
                if reports::FINAL_STATES.contains(&s.as_str()) {
                    let e = final_by.entry(t).or_default();
                    e.0 += n;
                    if s != "ACK" {
                        e.1.push(format!("{s} {n}"));
                    }
                } else {
                    *not_final.entry(s).or_default() += n;
                }
            }
            let finals = if final_by.is_empty() {
                "—".to_string()
            } else {
                esc(&final_by
                    .iter()
                    .map(|(t, (n, other))| {
                        if other.is_empty() {
                            format!("{t} {n}")
                        } else {
                            format!("{t} {n} (з них {})", other.join(", "))
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", "))
            };
            let not_final_n: i64 = not_final.values().sum();
            let not_final = if not_final.is_empty() {
                "0".to_string()
            } else {
                format!(
                    "<span class=\"b y\">{not_final_n}</span> ({})",
                    esc(&not_final
                        .iter()
                        .map(|(s, n)| format!("{s} {n}"))
                        .collect::<Vec<_>>()
                        .join(", "))
                )
            };
            let codes = |c: &[(String, i64, Vec<i64>)]| {
                if c.is_empty() {
                    "—".to_string()
                } else {
                    esc(&codes_words(c))
                }
            };
            rows.push(vec![
                esc(&pc.name),
                format!("{words}, {}", esc(&reports::day_words(d))),
                finals,
                not_final,
                codes(&refusals),
                codes(&tax),
            ]);
        }
    }
    b.push_str(&table(
        &[
            "ПК",
            "День",
            "Документи у фінальному стані",
            "Не у фінальному стані",
            "Відмови",
            "Помилки податкової",
        ],
        &rows,
    ));

    // 4. The comparison with the reference program.
    b.push_str("<h2>Порівняння з еталонною програмою</h2>");
    let mut rows = Vec::new();
    let mut without: Vec<&str> = Vec::new();
    for pc in &pcs {
        let has_companion: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM companions WHERE install_id = ?")
                .bind(&pc.id)
                .fetch_one(&mut *conn)
                .await?;
        let any_figures = days.iter().any(|(d, _)| {
            figures
                .get(&(pc.id.clone(), d.to_string()))
                .is_some_and(|f| f.comparison != Comparison::default())
        });
        if has_companion == 0 && !any_figures {
            without.push(&pc.name);
            continue;
        }
        for (d, words) in days {
            let Some(f) = figures.get(&(pc.id.clone(), d.to_string())) else {
                continue;
            };
            let mut row = vec![
                esc(&pc.name),
                format!("{words}, {}", esc(&reports::day_words(d))),
            ];
            row.extend(comparison_cells(&f.comparison));
            rows.push(row);
        }
    }
    if rows.is_empty() {
        b.push_str("<p class=\"m\">Еталонна програма не віддзеркалюється на жодному ПК.</p>");
    } else {
        b.push_str(&table(
            &[
                "ПК",
                "День",
                "Збіглося",
                "Розбіжностей",
                "Не віддзеркалено",
                "Зміни: однакові / різні / не порівняно",
                "Передано викликів",
                "Негаразди супутніх",
            ],
            &rows,
        ));
    }
    if !without.is_empty() && !rows.is_empty() {
        b.push_str(&format!(
            "<p class=\"m\">Без еталонної програми: {}.</p>",
            esc(&without.join(", "))
        ));
    }

    // 5. The registers needing attention.
    b.push_str("<h2>Каси, що потребують уваги</h2>");
    b.push_str(&registers_block(st, &regs, &names, now));

    // 6. The problems needing action.
    b.push_str("<h2>Проблеми, що потребують дій</h2>");
    b.push_str(&problems_block(st, &mut conn, &names, now).await?);
    Ok(b)
}

/// A day's comparison as cells: matched; diverged (red when any) with the top codes; not
/// mirrored with the top codes; shifts equal / differ (red when any) / not compared; the
/// recorder's forwarded calls; the trouble counters above zero by companion. `—` where the
/// companions do not count it.
pub(crate) fn comparison_cells(k: &Comparison) -> Vec<String> {
    let dash = |on: bool, cell: String| if on { cell } else { "—".to_string() };
    vec![
        dash(
            k.mirrored,
            if k.unverified > 0 {
                format!("{} (не перевірено {})", k.matched, k.unverified)
            } else {
                k.matched.to_string()
            },
        ),
        dash(
            k.mirrored,
            format!(
                "{}{}",
                flag(k.diverged, "r"),
                esc(&top_reasons(&k.diverged_by))
            ),
        ),
        dash(
            k.mirrored,
            format!(
                "{}{}",
                k.not_mirrored,
                esc(&top_reasons(&k.not_mirrored_by))
            ),
        ),
        dash(
            k.shifts,
            format!(
                "{} / {} / {}",
                k.shifts_equal,
                flag(k.shifts_differ, "r"),
                k.shifts_not_compared
            ),
        ),
        k.calls_forwarded
            .map(|n| n.to_string())
            .unwrap_or_else(|| "—".into()),
        if k.trouble.is_empty() && k.counters_reset.is_empty() {
            "—".into()
        } else {
            k.trouble
                .iter()
                .map(|(c, t, n)| format!("{}: {} <span class=\"b y\">{n}</span>", esc(c), esc(t)))
                .chain(
                    k.counters_reset.iter().map(|c| {
                        format!("{}: <span class=\"b y\">лічильники скинуто</span>", esc(c))
                    }),
                )
                .collect::<Vec<_>>()
                .join("<br>")
        },
    ]
}

/// The PC's updates: on or off, the channel's name, "only by the button". `—` — an older gateway:
/// it does not say, which is not "off".
fn updates_cell(pc: &Pc) -> String {
    let Some(u) = &pc.updates else {
        return "—".into();
    };
    let mut lines = vec![crate::channel::switch_cell(u).to_string()];
    if let Some(channel) = &u.channel {
        lines.push(format!("канал {}", esc(channel)));
    }
    if u.only_by_button == Some(true) {
        lines.push("лише за кнопкою".into());
    }
    lines.join("<br>")
}

/// The registers of the PC's newest report: those that ever worked / all of them.
fn registers_cell(pc: &Pc, regs: &[Reg]) -> String {
    if pc.last_report.is_none() {
        return "—".into();
    }
    let its: Vec<&Reg> = regs
        .iter()
        .filter(|r| r.current && r.install_id == pc.id)
        .collect();
    format!(
        "{} / {}",
        its.iter().filter(|r| r.used()).count(),
        its.len()
    )
}

/// The shifts the PC's companions compared with the reference program, today and yesterday: equal
/// / different. A day none was compared on is not named.
fn shifts_cell(
    pc: &Pc,
    figures: &BTreeMap<(String, String), Day>,
    days: &[(&str, &str); 2],
) -> String {
    let lines: Vec<String> = days
        .iter()
        .filter_map(|(d, words)| {
            let k = &figures.get(&(pc.id.clone(), d.to_string()))?.comparison;
            k.shifts.then(|| {
                format!(
                    "{words} {} / {}",
                    k.shifts_equal,
                    flag(k.shifts_differ, "r")
                )
            })
        })
        .collect();
    if lines.is_empty() {
        "—".into()
    } else {
        lines.join("<br>")
    }
}

/// The PC's health as shown: the stored one (from its newest report) "as of" that report when
/// it is older than the limit; yellow when its reports stalled; red on a mismatch with the
/// reference program today or yesterday.
fn pc_health(
    st: &AppState,
    pc: &Pc,
    now: DateTime<Utc>,
    limit: Duration,
    stalled: bool,
    figures: &BTreeMap<(String, String), Day>,
    days: &[(&str, &str); 2],
) -> String {
    let mut lvl = pc.health.clone();
    let mut why: Vec<String> = Vec::new();
    if !pc.reasons.is_empty() {
        why.push(esc(&pc.reasons));
    }
    if stalled {
        if level(&lvl) < 2 {
            lvl = "yellow".into();
        }
        why.push("звіти не надходять".into());
    }
    for (d, words) in days {
        if let Some(f) = figures.get(&(pc.id.clone(), d.to_string())) {
            for m in &f.mismatches {
                lvl = "red".into();
                why.push(format!(
                    "розбіжність з еталоном {words}: {} {}",
                    esc(m.words),
                    m.count
                ));
            }
        }
    }
    let as_of = if pc.health_is_old(now, limit) {
        match pc.last_report {
            Some(t) => format!("станом на {}: ", when(st, &Some(ts(t)))),
            None => "звітів не було: ".into(),
        }
    } else {
        String::new()
    };
    format!("{as_of}{} {}", badge(&lvl), why.join("; "))
}

fn registers_block(
    st: &AppState,
    regs: &[Reg],
    names: &BTreeMap<String, String>,
    now: DateTime<Utc>,
) -> String {
    let name_of = |id: &str| {
        names
            .get(id)
            .cloned()
            .unwrap_or_else(|| crate::names::short_id(id))
    };
    let title = |r: &Reg| {
        crate::names::register_title(
            r.point_name.as_deref(),
            r.address.as_deref(),
            Some(r.fiscal_number.as_str()),
            r.ordinal,
        )
    };
    let mut rows = Vec::new();
    let mut quiet = 0usize;
    let mut unused: BTreeMap<String, usize> = BTreeMap::new();
    for r in regs {
        if !r.current {
            rows.push(vec![
                esc(&name_of(&r.install_id)),
                esc(&title(r)),
                "—".into(),
                format!(
                    "<span class=\"b n\">не в останньому звіті</span> (востаннє {})",
                    when(st, &Some(r.updated_at.clone()))
                ),
                "—".into(),
                "—".into(),
                "—".into(),
                "—".into(),
                "—".into(),
                when(st, &Some(r.updated_at.clone())),
            ]);
            continue;
        }
        if !r.used() {
            *unused.entry(name_of(&r.install_id)).or_default() += 1;
            continue;
        }
        if !matches!(r.health.as_str(), "yellow" | "red") {
            quiet += 1;
            continue;
        }
        let shift = match (r.shift_opened_at.as_deref(), r.shift_open_s) {
            (Some(o), Some(s)) => format!(
                "{} (з {}, {} на час звіту)",
                esc(&r.shift_state),
                when(st, &Some(o.to_string())),
                esc(&reports::duration_words(s))
            ),
            (Some(o), None) => format!(
                "{} (з {})",
                esc(&r.shift_state),
                when(st, &Some(o.to_string()))
            ),
            _ => esc(&r.shift_state),
        };
        rows.push(vec![
            esc(&name_of(&r.install_id)),
            esc(&title(r)),
            esc(&r.mode),
            format!("{} {}", badge(&r.health), esc(&r.reasons)),
            shift,
            r.free_codes.to_string(),
            format!("{:.1} із 168", r.offline_s as f64 / 3600.0),
            r.held.to_string(),
            r.key_days
                .map(|d| d.to_string())
                .unwrap_or_else(|| "—".into()),
            age(now, parse_ts(&r.updated_at)),
        ]);
    }
    let mut b = if rows.is_empty() {
        "<p class=\"m\">Усі каси без зауважень.</p>".to_string()
    } else {
        table(
            &[
                "ПК",
                "Каса",
                "Режим",
                "Стан",
                "Зміна",
                "Офлайн-коди",
                "Офлайн, год",
                "Утримано",
                "Ключ, дн",
                "Звіт",
            ],
            &rows,
        )
    };
    if quiet > 0 {
        b.push_str(&format!(
            "<p>Ще без зауважень: {}.</p>",
            esc(&crate::names::registers_word(quiet))
        ));
    }
    if !unused.is_empty() {
        let n: usize = unused.values().sum();
        b.push_str(&format!(
            "<p class=\"m\">У списках, жодного разу не працювали (не враховуються): {} — {}.</p>",
            esc(&crate::names::registers_word(n)),
            esc(&unused
                .iter()
                .map(|(pc, n)| format!("ПК {pc}: {n}"))
                .collect::<Vec<_>>()
                .join(", "))
        ));
    }
    // The same fiscal number in the newest reports of two installations.
    let mut by_fn: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for r in regs
        .iter()
        .filter(|r| r.current && !r.fiscal_number.trim().is_empty())
    {
        let pcs = by_fn.entry(r.fiscal_number.as_str()).or_default();
        let n = name_of(&r.install_id);
        if !pcs.contains(&n) {
            pcs.push(n);
        }
    }
    for (fiscal, pcs) in by_fn.iter().filter(|(_, p)| p.len() > 1) {
        b.push_str(&format!(
            "<p class=\"err\">ФН {} звітують кілька установок: {}.</p>",
            esc(fiscal),
            esc(&pcs.join(", "))
        ));
    }
    b
}

async fn problems_block(
    st: &AppState,
    conn: &mut sqlx::SqliteConnection,
    names: &BTreeMap<String, String>,
    now: DateTime<Utc>,
) -> sqlx::Result<String> {
    let since_day = st.local_day(now - Duration::days(30));
    let since = ts(now - Duration::days(30));
    let rows = sqlx::query(
        "SELECT p.fingerprint, p.class, p.source, p.kind, p.code, p.status, p.regressed_version, \
         p.last_seen_at, \
         (SELECT GROUP_CONCAT(x, '|') FROM (SELECT DISTINCT o.install_id || ':' || \
            o.register_ordinal AS x FROM problem_occurrences o WHERE o.fingerprint = p.fingerprint \
            AND o.day >= ? ORDER BY x)), \
         (SELECT COALESCE(SUM(o.count), 0) FROM problem_occurrences o \
            WHERE o.fingerprint = p.fingerprint AND o.day >= ?) \
         FROM problems p WHERE (p.status = 'new' OR p.regressed_at IS NOT NULL) \
         AND p.last_seen_at >= ? ORDER BY p.last_seen_at DESC LIMIT 200",
    )
    .bind(&since_day)
    .bind(&since_day)
    .bind(&since)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::new();
    let (mut warnings, mut warning_times) = (0usize, 0i64);
    for r in &rows {
        let get = |i: usize| r.get::<Option<String>, _>(i).unwrap_or_default();
        let (source, kind) = (get(2), get(3));
        let times: i64 = r.get::<Option<i64>, _>(9).unwrap_or(0);
        if is_log_warning(&source, &kind) {
            warnings += 1;
            warning_times += times;
            continue;
        }
        let fp = get(0);
        // The PCs (by name) and the register ordinals the occurrences name.
        let mut by_pc: BTreeMap<String, Vec<i64>> = BTreeMap::new();
        for pair in get(8).split('|').filter(|p| !p.is_empty()) {
            if let Some((id, ord)) = pair.rsplit_once(':') {
                let name = names
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| crate::names::short_id(id));
                let e = by_pc.entry(name).or_default();
                if let Ok(o) = ord.parse::<i64>() {
                    if o >= 0 && !e.contains(&o) {
                        e.push(o);
                    }
                }
            }
        }
        let who = by_pc
            .iter()
            .map(|(pc, ords)| {
                if ords.is_empty() {
                    pc.clone()
                } else {
                    format!(
                        "{pc} (каса {})",
                        ords.iter()
                            .map(|o| format!("№{o}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            })
            .collect::<Vec<_>>()
            .join("; ");
        let status = match r.get::<Option<String>, _>(6) {
            Some(v) => format!("<span class=\"b r\">регресія {}</span>", esc(&v)),
            None => esc(&get(5)),
        };
        out.push(vec![
            link(st, &format!("/problem/{}", seg(&fp)), &fp),
            format!(
                "{} {}/{}/{}",
                esc(&get(1)),
                esc(&source),
                esc(&kind),
                esc(&get(4))
            ),
            status,
            if who.is_empty() {
                "—".into()
            } else {
                esc(&who)
            },
            times.to_string(),
            when(st, &r.get::<Option<String>, _>(7)),
        ]);
    }
    let mut b = if out.is_empty() {
        "<p class=\"m\">Нових проблем і регресій за 30 днів немає.</p>".to_string()
    } else {
        table(
            &[
                "Відбиток",
                "Що",
                "Статус",
                "ПК",
                "Разів за 30 днів",
                "Востаннє",
            ],
            &out,
        )
    };
    if warnings > 0 {
        b.push_str(&format!(
            "<p class=\"m\">Попередження журналу (без окремих сповіщень): відбитків {warnings}, \
             разів за 30 днів {warning_times} — {}.</p>",
            link(st, "/problems", "див. «Проблеми»")
        ));
    }
    let crashes = sqlx::query(
        "SELECT install_id, received_at, location, version, fatal FROM crash_events \
         WHERE received_at >= ? ORDER BY received_at DESC LIMIT 50",
    )
    .bind(ts(now - Duration::hours(24)))
    .fetch_all(&mut *conn)
    .await?;
    b.push_str("<h3>Падіння за 24 години</h3>");
    let rows: Vec<Vec<String>> = crashes
        .iter()
        .map(|r| {
            let id: String = r.get(0);
            vec![
                esc(&names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| crate::names::short_id(&id))),
                esc(&r.get::<String, _>(2)),
                esc(&r.get::<String, _>(3)),
                if r.get::<i64, _>(4) != 0 {
                    "<span class=\"b r\">аварійне</span>".into()
                } else {
                    "паніка задачі".into()
                },
                when(st, &r.get::<Option<String>, _>(1)),
            ]
        })
        .collect();
    if rows.is_empty() {
        b.push_str("<p class=\"m\">Падінь не було.</p>");
    } else {
        b.push_str(&table(&["ПК", "Місце", "Версія", "Вид", "Коли"], &rows));
    }
    Ok(b)
}

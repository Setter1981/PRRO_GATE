//! What a person should look at: the lists of the page «Увага».

use chrono::{DateTime, Duration, Utc};
use prro_license_contract::AttachmentState;
use sqlx::Row;

use crate::keys::delegation_in_force;
use crate::state::AppState;
use crate::store::{all_registers, time_of, Register};
use crate::term::{standing, trial_end, Standing};
use crate::util::ts;

/// A trial is listed as new for this long.
pub const NEW_TRIAL_DAYS: i64 = 7;
pub const TRIAL_ENDS_WITHIN_DAYS: i64 = 3;
pub const TERM_ENDS_WITHIN_DAYS: i64 = 7;
pub const NOT_SEEN_DAYS: i64 = 30;
pub const DELEGATION_ENDS_WITHIN_DAYS: i64 = 60;

pub enum DelegationSays {
    /// Nothing is issued.
    NoneInForce,
    EndsSoon(DateTime<Utc>),
    Fine(DateTime<Utc>),
}

pub struct Attention {
    pub delegation: DelegationSays,
    /// Begun within [`NEW_TRIAL_DAYS`], the newest first: when, and whether a person gave it.
    pub new_trials: Vec<(DateTime<Utc>, bool, Register)>,
    pub trials_ending: Vec<Register>,
    /// The last paid day is near, or the days of grace are running.
    pub terms_ending: Vec<Register>,
    /// An attachment or a change of the dealer waits for a person.
    pub dealers_asked: Vec<Register>,
    /// The last check named a tax number that is not the owner's.
    pub owner_disputed: Vec<Register>,
    /// A term is in force and the register is silent.
    pub not_seen: Vec<Register>,
}

pub async fn attention(st: &AppState) -> sqlx::Result<Attention> {
    let now = st.now();
    let today = st.day(now);
    let mut conn = st.pool.acquire().await?;
    let delegation = match delegation_in_force(&mut conn, st, now).await? {
        None => DelegationSays::NoneInForce,
        Some(d) if d.valid_to - now <= Duration::days(DELEGATION_ENDS_WITHIN_DAYS) => {
            DelegationSays::EndsSoon(d.valid_to)
        }
        Some(d) => DelegationSays::Fine(d.valid_to),
    };
    let registers: Vec<Register> = all_registers(&mut conn)
        .await?
        .into_iter()
        .filter(|r| r.production)
        .collect();
    let rows = sqlx::query(
        "SELECT fiscal_number, started_at, given_by FROM trials WHERE started_at >= ? \
         ORDER BY started_at DESC, id DESC",
    )
    .bind(ts(now - Duration::days(NEW_TRIAL_DAYS)))
    .fetch_all(&mut *conn)
    .await?;
    let mut new_trials = Vec::new();
    for r in &rows {
        let fiscal_number: String = r.try_get(0)?;
        let by_person = r.try_get::<String, _>(2)? != "check";
        if let Some(reg) = registers.iter().find(|x| x.fiscal_number == fiscal_number) {
            new_trials.push((time_of(r.try_get(1)?)?, by_person, reg.clone()));
        }
    }
    let mut a = Attention {
        delegation,
        new_trials,
        trials_ending: Vec::new(),
        terms_ending: Vec::new(),
        dealers_asked: Vec::new(),
        owner_disputed: Vec::new(),
        not_seen: Vec::new(),
    };
    for r in registers {
        match standing(r.paid_until, r.trial_started_at, now, st.tz) {
            Standing::Term { .. } => {
                if r.paid_until
                    .is_some_and(|d| (d - today).num_days() <= TERM_ENDS_WITHIN_DAYS)
                {
                    a.terms_ending.push(r.clone());
                }
                if now - r.last_seen_at > Duration::days(NOT_SEEN_DAYS) {
                    a.not_seen.push(r.clone());
                }
            }
            Standing::Trial { started, .. } => {
                if trial_end(started) - now <= Duration::days(TRIAL_ENDS_WITHIN_DAYS) {
                    a.trials_ending.push(r.clone());
                }
            }
            Standing::Nothing => {}
        }
        if r.another_tax_number().is_some() {
            a.owner_disputed.push(r.clone());
        }
        if matches!(
            r.attachment,
            Some(AttachmentState::Requested | AttachmentState::ChangeRequested)
        ) {
            a.dealers_asked.push(r);
        }
    }
    a.terms_ending.sort_by_key(|r| r.paid_until);
    a.trials_ending.sort_by_key(|r| r.trial_started_at);
    a.not_seen.sort_by_key(|r| r.last_seen_at);
    Ok(a)
}

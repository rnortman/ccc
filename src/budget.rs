//! The month-to-date spend ledger of each API key account on this host, the
//! view selection takes of it, and the `ccc budget` command.
//!
//! One ledger per key, `<state home>/ccc/budget/<name>.json`, read and
//! rewritten under an exclusive lock on the sibling `<name>.lock`. A ledger
//! whose `month` is not the current month in the key's `reset_tz` reads as
//! empty for the current one: that is the monthly refill.
//!
//! `ccc budget` also shows and clears the profiles' exhausted flags, which
//! [`crate::limits`] keeps.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use claude_usage_mqtt_core::{AccountKind, AccountSpend, Exhausted};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::bus::{Bus, Remote};
use crate::config::{ApiKeyConfig, Config, EnvSource};
use crate::fsutil::{ensure_private_dir, load_json, write_atomically, FileLock};
use crate::limits::{self, Limits, LimitsFile};

const LEDGER_VERSION: u32 = 1;

/// This host's spend on one key in one month.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ledger {
    pub v: u32,
    /// `YYYY-MM` in the key's `reset_tz`.
    pub month: String,
    /// The sum of the per-result costs Claude Code stated
    /// (`model_usage_since_last_result`) for this host's key turns this month.
    pub usd: f64,
    /// Key turns charged this month, measured or not.
    pub turns: u64,
    /// Key turns that ended with no cost figure; charged nothing.
    pub unmeasured_turns: u64,
    /// The operator's correction from `ccc budget set`.
    pub adjust_usd: f64,
    /// The last time this host saw the key refused for spend.
    pub exhausted: Option<Exhausted>,
    /// The last time an operator cleared the flag on this host.
    pub cleared_at: Option<Timestamp>,
    pub updated_at: Timestamp,
    /// Each measured key turn this month, in charge order. A ledger begun by
    /// a `ccc` that kept no times has spend in `usd` that none of these
    /// account for.
    #[serde(default)]
    pub charges: Vec<Charge>,
    /// Each `ccc budget set` on this host this month, in entry order.
    #[serde(default)]
    pub corrections: Vec<Correction>,
}

/// One measured key turn's cost, stamped when the turn was charged.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Charge {
    pub at: Timestamp,
    pub usd: f64,
}

/// A figure the Platform showed, entered with `ccc budget set`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Correction {
    /// When `set` ran.
    pub entered_at: Timestamp,
    /// When the Platform showed the figure.
    pub at: Timestamp,
    /// The month's spend as of `at`.
    pub spent_usd: f64,
    /// The remaining figure entered, when `--remaining` was used.
    pub remaining_usd: Option<f64>,
    /// The correction this entry produced.
    pub adjust_usd: f64,
}

impl Ledger {
    fn empty(month: String, now: Timestamp) -> Ledger {
        Ledger {
            v: LEDGER_VERSION,
            month,
            usd: 0.0,
            turns: 0,
            unmeasured_turns: 0,
            adjust_usd: 0.0,
            exhausted: None,
            cleared_at: None,
            updated_at: now,
            charges: Vec::new(),
            corrections: Vec::new(),
        }
    }

    /// What this host publishes as its spend: the measured sum plus the
    /// operator's correction.
    pub fn figure(&self) -> f64 {
        self.usd + self.adjust_usd
    }
}

/// The publisher and host whose retained account records are this host's
/// own copy of its ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub publisher: String,
    pub host: String,
}

/// The budget period `now` falls in for `key`: the calendar month in its
/// `reset_tz`.
pub fn month_of(key: &ApiKeyConfig, now: Timestamp) -> Result<String> {
    Ok(now.to_zoned(reset_zone(key)?).strftime("%Y-%m").to_string())
}

fn reset_zone(key: &ApiKeyConfig) -> Result<jiff::tz::TimeZone> {
    jiff::tz::TimeZone::get(&key.reset_tz).with_context(|| format!("reset_tz {:?}", key.reset_tz))
}

/// The start of the calendar month `now` falls in, in `key`'s `reset_tz`,
/// and the start of the next one.
pub fn month_bounds(key: &ApiKeyConfig, now: Timestamp) -> Result<(Timestamp, Timestamp)> {
    let tz = reset_zone(key)?;
    let first = now.to_zoned(tz.clone()).date().first_of_month();
    let next = first.last_of_month().tomorrow()?;
    let start_of = |d: jiff::civil::Date| -> Result<Timestamp> {
        Ok(d.to_zoned(tz.clone())?.start_of_day()?.timestamp())
    };
    Ok((start_of(first)?, start_of(next)?))
}

/// Where a key's pace line stands at an instant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaceLine {
    /// The start of the next month in `reset_tz`.
    pub month_end: Timestamp,
    /// When the line reaches the spendable budget: `month_end` less the
    /// key's `pace_end_earlier_h`.
    pub pace_end: Timestamp,
    /// The spendable budget (`budget_usd - reserve_usd`) times the elapsed
    /// fraction of the span from the month's start to `pace_end`.
    pub pace_usd: f64,
}

/// `key`'s pace line at `now`, ending `pace_end_earlier_h` hours before the
/// month does.
pub fn pace_line(key: &ApiKeyConfig, pace_end_earlier_h: f64, now: Timestamp) -> Result<PaceLine> {
    let (start, month_end) = month_bounds(key, now)?;
    let offset = jiff::SignedDuration::try_from_secs_f64(pace_end_earlier_h * 3600.0)
        .with_context(|| format!("pace_end_earlier_h {pace_end_earlier_h}"))?;
    let pace_end = month_end.checked_sub(offset)?;
    let spendable = key.budget_usd - key.reserve_usd;
    let fraction = if now >= pace_end {
        1.0
    } else {
        let elapsed = now.duration_since(start).as_secs_f64();
        let span = pace_end.duration_since(start).as_secs_f64();
        if span > 0.0 {
            (elapsed / span).clamp(0.0, 1.0)
        } else {
            1.0
        }
    };
    Ok(PaceLine {
        month_end,
        pace_end,
        pace_usd: spendable * fraction,
    })
}

/// The figure `ccc budget set` was given.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Figure {
    /// The month's spend.
    Spent(f64),
    /// What is left of the key's `budget_usd`.
    Remaining(f64),
}

/// A figure the Platform showed and when it showed it: now when `at` is
/// `None`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reading {
    pub figure: Figure,
    pub at: Option<Timestamp>,
}

/// What `set_spent` did.
#[derive(Debug, Clone, PartialEq)]
pub struct Corrected {
    pub ledger: Ledger,
    /// The reading's time.
    pub at: Timestamp,
    /// The month's spend as of `at`.
    pub spent_usd: f64,
    /// This host's charges stamped after `at`.
    pub after_usd: f64,
    /// Where the corrected figure may be wrong.
    pub notes: Vec<String>,
}

impl Corrected {
    /// The month's spend now, as set.
    pub fn target_usd(&self) -> f64 {
        self.spent_usd + self.after_usd
    }
}

/// What to do with a ledger file that does not parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Damaged {
    Refuse,
    Replace,
}

/// The ledger directory and the operations on the ledgers in it.
#[derive(Debug, Clone)]
pub struct Ledgers {
    dir: PathBuf,
}

impl Ledgers {
    /// `$XDG_STATE_HOME/ccc/budget`, or `~/.local/state/ccc/budget`.
    pub fn in_env(env: &dyn EnvSource) -> Ledgers {
        Ledgers::at(crate::config::state_home_in(env).join("ccc/budget"))
    }

    pub fn at(dir: PathBuf) -> Ledgers {
        Ledgers { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.json"))
    }

    fn lock(&self, name: &str) -> Result<FileLock> {
        ensure_private_dir(&self.dir)?;
        FileLock::lock(&self.dir.join(format!("{name}.lock")), "budget lock")
    }

    /// The file's ledger, or `None` when there is none.
    fn load(path: &Path) -> Result<Option<Ledger>> {
        load_json(path, "budget ledger")
    }

    /// `name`'s ledger for the month of `now`: empty when there is no file or
    /// the file is of another month.
    pub fn read(&self, name: &str, key: &ApiKeyConfig, now: Timestamp) -> Result<Ledger> {
        let month = month_of(key, now)?;
        Ok(match Self::load(&self.path(name))? {
            Some(ledger) if ledger.month == month => ledger,
            _ => Ledger::empty(month, now),
        })
    }

    /// Reads `name`'s ledger for the month of `now` under its lock, applies
    /// `change`, stamps `updated_at` and writes it back.
    fn update(
        &self,
        name: &str,
        key: &ApiKeyConfig,
        now: Timestamp,
        damaged: Damaged,
        change: impl FnOnce(&mut Ledger) -> Result<()>,
    ) -> Result<Ledger> {
        let month = month_of(key, now)?;
        let _lock = self.lock(name)?;
        let path = self.path(name);
        let loaded = match (Self::load(&path), damaged) {
            (Ok(loaded), _) => loaded,
            (Err(_), Damaged::Replace) => None,
            (Err(e), Damaged::Refuse) => return Err(e),
        };
        let mut ledger = match loaded {
            Some(ledger) if ledger.month == month => ledger,
            _ => Ledger::empty(month, now),
        };
        change(&mut ledger)?;
        ledger.updated_at = now;
        let mut text = serde_json::to_string_pretty(&ledger)?;
        text.push('\n');
        write_atomically(&path, &text)?;
        Ok(ledger)
    }

    /// Charges one key turn: the sum of the costs its process's results
    /// stated, or nothing and one more unmeasured turn when none stated one.
    // TODO(api-key-assumptions-unconfirmed): A3 — the charge is Claude Code's
    // own `model_usage_since_last_result` cost, which has never been compared
    // with what the Platform bills for a key turn.
    pub fn charge(
        &self,
        name: &str,
        key: &ApiKeyConfig,
        now: Timestamp,
        cost: Option<f64>,
    ) -> Result<Ledger> {
        self.update(name, key, now, Damaged::Refuse, |ledger| {
            ledger.turns += 1;
            match cost.filter(|c| c.is_finite() && *c >= 0.0) {
                Some(cost) => {
                    ledger.usd += cost;
                    ledger.charges.push(Charge { at: now, usd: cost });
                }
                None => ledger.unmeasured_turns += 1,
            }
            Ok(())
        })
    }

    /// Counts `turns` key turns whose spend `ccc` could not see: each adds to
    /// `turns` and `unmeasured_turns`, and nothing to `usd`.
    pub fn charge_unmeasured(
        &self,
        name: &str,
        key: &ApiKeyConfig,
        now: Timestamp,
        turns: u64,
    ) -> Result<Ledger> {
        self.update(name, key, now, Damaged::Refuse, |ledger| {
            ledger.turns += turns;
            ledger.unmeasured_turns += turns;
            Ok(())
        })
    }

    /// Records that the provider refused a key turn for spend.
    pub fn mark_exhausted(
        &self,
        name: &str,
        key: &ApiKeyConfig,
        now: Timestamp,
        session: Option<String>,
        message: &str,
    ) -> Result<Ledger> {
        self.update(name, key, now, Damaged::Refuse, |ledger| {
            ledger.exhausted = Some(Exhausted::new(now, session, Some(message.to_string())));
            Ok(())
        })
    }

    /// Takes `reading` as the month's spend as of its time `T`, and sets this
    /// host's correction so that its figure plus every other publisher's and
    /// host's figure for the month equals that spend plus this host's charges
    /// stamped after `T`. Other hosts' spend after `T` is not known and counts
    /// as 0; a note names each host whose record changed after `T` and does
    /// not state zero turns this month. The entry is recorded in the ledger's
    /// `corrections`. With the bus off the ledger alone is reconciled; an
    /// unreadable broker is refused. A damaged ledger is replaced.
    pub fn set_spent(
        &self,
        name: &str,
        key: &ApiKeyConfig,
        now: Timestamp,
        reading: Reading,
        remote: RemoteRead<'_>,
    ) -> Result<Corrected> {
        let (spent, remaining) = match reading.figure {
            Figure::Spent(spent) => {
                if !spent.is_finite() || spent < 0.0 {
                    bail!("--spent must be a finite number of dollars, at least 0 (got {spent})");
                }
                (spent, None)
            }
            Figure::Remaining(left) => {
                if !left.is_finite() {
                    bail!("--remaining must be a finite number of dollars (got {left})");
                }
                if left > key.budget_usd {
                    bail!(
                        "--remaining ${left:.2} is above {name}'s budget_usd ${:.2}, so the spent figure would be below 0",
                        key.budget_usd
                    );
                }
                (key.budget_usd - left, Some(left))
            }
        };
        let at = reading.at.unwrap_or(now);
        if at > now {
            bail!("--at {at} is after now ({now})");
        }
        let month = month_of(key, now)?;
        let (start, _) = month_bounds(key, now)?;
        if at < start {
            bail!(
                "--at {at} is before {name}'s month {month} began ({start} in {}); a reading from another month says nothing about this one",
                key.reset_tz
            );
        }
        let mut notes = Vec::new();
        let others = match remote {
            RemoteRead::Off => 0.0,
            RemoteRead::Unavailable => bail!(
                "the broker could not be read, so the other hosts' spend on {name} is unknown; nothing was changed"
            ),
            RemoteRead::Records(records, me) => {
                let mut sum = 0.0;
                for r in others(records, name, &month, me) {
                    sum += r.usd;
                    // A record stating no turn this month charged nothing,
                    // however recent its `updated_at`.
                    if reading.at.is_some() && r.updated_at > at && r.turns != Some(0) {
                        notes.push(format!(
                            "{}/{} has charged {name} since {at:.0} (its record changed at {:.0}); its spend after {at:.0} is not known here and is not counted",
                            r.publisher, r.host, r.updated_at
                        ));
                    }
                }
                sum
            }
        };
        let mut after_usd = 0.0;
        let ledger = self.update(name, key, now, Damaged::Replace, |ledger| {
            after_usd = ledger
                .charges
                .iter()
                .filter(|c| c.at > at)
                // From +0.0: an empty `sum` of f64 is -0.0, printed "$-0.00".
                .fold(0.0, |sum, c| sum + c.usd);
            let timed: f64 = ledger.charges.iter().map(|c| c.usd).sum();
            let first_timed = ledger.charges.iter().map(|c| c.at).min().unwrap_or(now);
            if ledger.usd - timed > 1e-9 && at < first_timed {
                notes.push(format!(
                    "{name}'s turns before {first_timed:.0} were charged by an earlier ccc without times; they are counted as before {at:.0}"
                ));
            }
            ledger.adjust_usd = spent + after_usd - others - ledger.usd;
            ledger.corrections.push(Correction {
                entered_at: now,
                at,
                spent_usd: spent,
                remaining_usd: remaining,
                adjust_usd: ledger.adjust_usd,
            });
            Ok(())
        })?;
        Ok(Corrected {
            ledger,
            at,
            spent_usd: spent,
            after_usd,
            notes,
        })
    }

    /// Clears the exhausted flag on this host: `cleared_at` is now, or one
    /// second past the newest flag in `remote` when that flag is ahead of this
    /// host's clock. Returns the ledger and, in that second case, a note.
    pub fn clear(
        &self,
        name: &str,
        key: &ApiKeyConfig,
        now: Timestamp,
        remote: &[AccountSpend],
    ) -> Result<(Ledger, Option<String>)> {
        let month = month_of(key, now)?;
        let (at, note) = clear_point(
            remote
                .iter()
                .filter(|r| r.account == name && r.period == month)
                .filter_map(|r| r.exhausted.as_ref().map(|e| e.at)),
            now,
        );
        let ledger = self.update(name, key, now, Damaged::Refuse, |ledger| {
            ledger.exhausted = None;
            ledger.cleared_at = Some(at);
            Ok(())
        })?;
        Ok((ledger, note))
    }
}

/// When a clear on this host takes effect, given the `at` of every flag
/// other publishers and hosts hold on the account: `now`, or one second past
/// the newest flag when that flag is at or ahead of this host's clock, with a
/// note saying so.
pub(crate) fn clear_point(
    remote_flags: impl Iterator<Item = Timestamp>,
    now: Timestamp,
) -> (Timestamp, Option<String>) {
    match remote_flags.max() {
        Some(flag) if flag >= now => {
            let at = flag + jiff::SignedDuration::from_secs(1);
            (
                at,
                Some(format!(
                    "the newest exhausted flag ({flag}) is ahead of this host's clock; cleared as of {at}"
                )),
            )
        }
        _ => (now, None),
    }
}

/// The records of `remote` for `account` in `month`, except `me`'s own.
pub(crate) fn others<'a>(
    remote: &'a [AccountSpend],
    account: &'a str,
    month: &'a str,
    me: &'a Identity,
) -> impl Iterator<Item = &'a AccountSpend> + 'a {
    remote.iter().filter(move |r| {
        r.account == account
            && r.period == month
            && !(r.publisher == me.publisher && r.host == me.host)
    })
}

/// This host's ledger as its account-spend record in the agent tree.
fn to_account_spend(
    name: &str,
    key: &ApiKeyConfig,
    ledger: &Ledger,
    me: &Identity,
) -> AccountSpend {
    let mut spend = AccountSpend::new(
        name,
        AccountKind::ApiKey,
        me.publisher.clone(),
        me.host.clone(),
        ledger.month.clone(),
        ledger.figure(),
        ledger.updated_at,
    );
    spend.turns = Some(ledger.turns);
    spend.unmeasured_turns = Some(ledger.unmeasured_turns);
    spend.budget_usd = Some(key.budget_usd);
    spend.exhausted = ledger.exhausted.clone();
    spend.cleared_at = ledger.cleared_at;
    spend
}

/// A record left out of a view because its period is not the key's current
/// month.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Ignored {
    pub publisher: String,
    pub host: String,
    pub period: String,
}

/// What selection, `ccc which` and `ccc budget` know about one key.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BudgetView {
    pub month: String,
    /// This host's figure plus every other publisher's and host's.
    pub spent_usd: f64,
    /// This host's figure.
    pub local_usd: f64,
    pub budget_usd: f64,
    pub reserve_usd: f64,
    pub turns: u64,
    pub unmeasured_turns: u64,
    /// The flag in force: the newest one, unless a newer clear outranks it.
    pub exhausted: Option<Exhausted>,
    /// Whether other hosts' records were read.
    pub remote: bool,
    /// The bus is on and the broker could not be read, so `spent_usd` is
    /// this host's figure alone.
    pub broker_unreadable: bool,
    /// The start of the next month in `reset_tz`.
    pub month_end: Timestamp,
    /// When the pace line reaches the spendable budget.
    pub pace_end: Timestamp,
    /// The pace line now.
    pub pace_usd: f64,
    /// This host's corrections this month, in entry order.
    pub corrections: Vec<Correction>,
    /// Why this host's ledger could not be read; its figure is then 0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ledger_error: Option<String>,
    /// Records for this key with another period, by publisher and host.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<Ignored>,
}

impl BudgetView {
    /// This host's ledger read, no exhausted flag, and spend short of the
    /// budget less the reserve. An unreadable ledger leaves this host's spend
    /// unknown, and a key is not spent on a guess.
    pub fn in_budget(&self) -> bool {
        self.ledger_error.is_none()
            && self.exhausted.is_none()
            && self.spent_usd < self.budget_usd - self.reserve_usd
    }

    /// Spend below the pace line, on whatever spend figure the view holds.
    pub fn under_line(&self) -> bool {
        self.spent_usd < self.pace_usd
    }

    /// In budget, other hosts' spend known, and under the pace line: the
    /// test for taking the key ahead of quota.
    pub fn on_pace(&self) -> bool {
        self.in_budget() && !self.broker_unreadable && self.under_line()
    }

    /// Why an in-budget view is not [`on_pace`](Self::on_pace).
    pub fn pace_reason(&self) -> String {
        if self.broker_unreadable {
            "spend on other hosts unknown (the broker could not be read)".to_string()
        } else {
            format!(
                "over its pace line: ${:.2} of ${:.2}",
                self.spent_usd, self.pace_usd
            )
        }
    }

    /// A parenthesised [`THIS_HOST_ONLY`] suffix when the view read no other
    /// host's records; empty otherwise.
    pub fn this_host_suffix(&self) -> String {
        if self.remote {
            String::new()
        } else {
            format!(" ({THIS_HOST_ONLY})")
        }
    }
}

/// The outcome of reading other hosts' account records, as a view takes it.
#[derive(Debug, Clone, Copy)]
pub enum RemoteRead<'a> {
    /// This host's ledgers are the whole picture; see [`Remote::Off`].
    Off,
    /// This host publishes and the broker could not be read.
    Unavailable,
    /// Every retained account record, read as this host's identity.
    Records(&'a [AccountSpend], &'a Identity),
}

impl<'a> RemoteRead<'a> {
    /// The records and identity of a successful read.
    pub fn records(self) -> Option<(&'a [AccountSpend], &'a Identity)> {
        match self {
            RemoteRead::Records(r, me) => Some((r, me)),
            _ => None,
        }
    }
}

/// The view of `name` from this host's `ledger` and, when they could be
/// read, every retained account record (`remote`), with its pace line ending
/// `pace_end_earlier_h` hours before the month does. This host's own retained
/// record is ignored: the ledger is authoritative for it.
pub fn view(
    name: &str,
    key: &ApiKeyConfig,
    pace_end_earlier_h: f64,
    now: Timestamp,
    ledger: std::result::Result<Ledger, String>,
    remote_read: RemoteRead<'_>,
) -> Result<BudgetView> {
    let month = month_of(key, now)?;
    let pace = pace_line(key, pace_end_earlier_h, now)?;
    let remote = remote_read.records();
    let (local, ledger_error) = match ledger {
        Ok(ledger) => (ledger, None),
        Err(e) => (Ledger::empty(month.clone(), now), Some(e)),
    };
    // The combining rules read only account, period and the figures, so the
    // local record's publisher and host are immaterial here.
    let anonymous = Identity {
        publisher: String::new(),
        host: String::new(),
    };
    let me = remote.map_or(&anonymous, |(_, me)| me);
    let mut records = vec![to_account_spend(name, key, &local, me)];
    let mut ignored = Vec::new();
    if let Some((remote, me)) = remote {
        records.extend(others(remote, name, &month, me).cloned());
        ignored.extend(
            remote
                .iter()
                .filter(|r| r.account == name && r.period != month)
                .map(|r| Ignored {
                    publisher: r.publisher.clone(),
                    host: r.host.clone(),
                    period: r.period.clone(),
                }),
        );
    }
    Ok(BudgetView {
        spent_usd: claude_usage_mqtt_core::total_usd(&records, name, &month),
        local_usd: local.figure(),
        budget_usd: key.budget_usd,
        reserve_usd: key.reserve_usd,
        turns: local.turns,
        unmeasured_turns: local.unmeasured_turns,
        exhausted: claude_usage_mqtt_core::exhausted(&records, name, &month, None, now).cloned(),
        remote: remote.is_some(),
        broker_unreadable: matches!(remote_read, RemoteRead::Unavailable),
        month_end: pace.month_end,
        pace_end: pace.pace_end,
        pace_usd: pace.pace_usd,
        corrections: local.corrections.clone(),
        ledger_error,
        ignored,
        month,
    })
}

/// Every configured key's view, failing on the first that cannot be built.
pub fn views(
    cfg: &Config,
    ledgers: &Ledgers,
    now: Timestamp,
    remote: RemoteRead<'_>,
) -> Result<BTreeMap<String, BudgetView>> {
    each_view(cfg, ledgers, now, remote)
        .map(|(name, v)| Ok((name.clone(), v?)))
        .collect()
}

/// A profile's flags in force, by bucket name.
pub type ProfileFlags = BTreeMap<String, Exhausted>;

/// What one account read found, resolved at the read's clock.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Accounts {
    /// Every configured key's budget view that could be built.
    pub keys: BTreeMap<String, BudgetView>,
    /// Every configured profile's flags in force; a profile with none maps
    /// to an empty set.
    pub flags: BTreeMap<String, ProfileFlags>,
}

/// Every configured key's view and every configured profile's flags in force
/// at `now`, from this host's ledgers and limits files and the account
/// records in the bus's cache, for selection and `ccc which`. When the broker
/// cannot be read both are this host's alone; the bus's notes say why. A key
/// view that cannot be built is reported on stderr and left out.
pub fn bus_accounts(cfg: &Config, env: &dyn EnvSource, now: Timestamp, bus: &dyn Bus) -> Accounts {
    // With no key and no profile there is nothing to read for.
    if cfg.claude.api_keys.is_empty() && cfg.claude.profiles.is_empty() {
        return Accounts::default();
    }
    let ledgers = Ledgers::in_env(env);
    let files = limits_files(cfg, &Limits::in_env(env), now);
    let me = read_identity(cfg, bus);
    let remote = bus.accounts();
    let remote = remote_of(&remote, &me);
    Accounts {
        keys: lenient(each_view(cfg, &ledgers, now, remote)),
        flags: flags_in_force(&files, remote.records(), now),
    }
}

/// Each profile's flags in force at `now`, from its limits file in `files`
/// and the records of the account read.
fn flags_in_force(
    files: &BTreeMap<String, LimitsFile>,
    remote: Option<(&[AccountSpend], &Identity)>,
    now: Timestamp,
) -> BTreeMap<String, ProfileFlags> {
    files
        .iter()
        .map(|(p, file)| (p.clone(), limits::in_force(p, file, remote, now)))
        .collect()
}

/// The views of `views` that could be built; the rest reported on stderr.
fn lenient<'a>(
    views: impl Iterator<Item = (&'a String, Result<BudgetView>)>,
) -> BTreeMap<String, BudgetView> {
    views
        .filter_map(|(name, v)| match v {
            Ok(v) => Some((name.clone(), v)),
            Err(e) => {
                crate::harness::diag(format_args!(
                    "warning: no budget view for API key {name}: {e:#}"
                ));
                None
            }
        })
        .collect()
}

/// The identity `bus`'s account records are read as: `cfg`'s, which must be
/// the one `bus` writes as when it publishes.
fn read_identity(cfg: &Config, bus: &dyn Bus) -> Identity {
    let me = crate::bus::identity_of(cfg);
    debug_assert!(
        bus.identity().is_none_or(|writes_as| *writes_as == me),
        "the bus writes as {:?} but reads as {me:?}",
        bus.identity()
    );
    me
}

/// The read's outcome, a successful one read as `me`.
fn remote_of<'a>(remote: &'a Remote, me: &'a Identity) -> RemoteRead<'a> {
    match remote {
        Remote::Records(records) => RemoteRead::Records(records.as_slice(), me),
        Remote::Unavailable(_) => RemoteRead::Unavailable,
        Remote::Off => RemoteRead::Off,
    }
}

/// This host's level for every configured key whose ledger can be read, a
/// key never charged having a zero level, and its record of every configured
/// profile's flags.
fn levels(
    cfg: &Config,
    ledgers: &Ledgers,
    files: &BTreeMap<String, LimitsFile>,
    now: Timestamp,
    me: &Identity,
) -> Vec<AccountSpend> {
    let keys = cfg.claude.api_keys.iter().filter_map(|(name, key)| {
        let ledger = ledgers.read(name, key, now).ok()?;
        Some(to_account_spend(name, key, &ledger, me))
    });
    let profiles = files
        .iter()
        .map(|(p, file)| limits::to_account_spend(p, file, me));
    keys.chain(profiles).collect()
}

/// This host's limits file of every configured profile, read once.
fn limits_files(cfg: &Config, limits: &Limits, now: Timestamp) -> BTreeMap<String, LimitsFile> {
    cfg.claude
        .profiles
        .iter()
        .map(|p| (p.clone(), limits.read(p, now)))
        .collect()
}

/// Publishes `ledger` as this host's level for key `name`; nothing when the
/// bus is off.
pub fn publish_level(bus: &dyn Bus, name: &str, key: &ApiKeyConfig, ledger: &Ledger) {
    if let Some(me) = bus.identity() {
        bus.put_account(to_account_spend(name, key, ledger, me));
    }
}

/// Republishes this host's level for every key and its record of every
/// profile's flags, so a publish lost earlier is repaired. Once per process
/// that publishes; nothing when the bus does not.
pub fn publish_levels(cfg: &Config, env: &dyn EnvSource, now: Timestamp, bus: &dyn Bus) {
    let Some(me) = bus.identity() else {
        return;
    };
    let files = limits_files(cfg, &Limits::in_env(env), now);
    put_levels(cfg, &Ledgers::in_env(env), &files, now, me, bus);
}

/// [`publish_levels`] as `me`, from `ledgers` and the limits `files` already
/// read.
fn put_levels(
    cfg: &Config,
    ledgers: &Ledgers,
    files: &BTreeMap<String, LimitsFile>,
    now: Timestamp,
    me: &Identity,
    bus: &dyn Bus,
) {
    for level in levels(cfg, ledgers, files, now, me) {
        bus.put_account(level);
    }
}

/// Each configured key, in name order, with its view or why it has none.
fn each_view<'a>(
    cfg: &'a Config,
    ledgers: &'a Ledgers,
    now: Timestamp,
    remote: RemoteRead<'a>,
) -> impl Iterator<Item = (&'a String, Result<BudgetView>)> + 'a {
    cfg.claude.api_keys.iter().map(move |(name, key)| {
        let ledger = ledgers.read(name, key, now).map_err(|e| format!("{e:#}"));
        let earlier_h = cfg.tuning.pace_end_earlier_h(name);
        (name, view(name, key, earlier_h, now, ledger, remote))
    })
}

/// What `ccc budget` was asked to do.
#[derive(Debug, Clone, PartialEq)]
pub enum BudgetCommand {
    Show { json: bool },
    Set { name: String, reading: Reading },
    Clear { name: String },
}

/// Everything `ccc budget` reads from outside itself.
pub struct BudgetCtx<'a> {
    pub cfg: &'a Config,
    pub ledgers: &'a Ledgers,
    pub limits: &'a Limits,
    pub now: Timestamp,
    /// Opens the bus, which is read for other hosts' records whether or not
    /// the bus is on, and written with this host's only when it is. Called
    /// only when the command names no unknown account and a key or a profile
    /// is configured.
    pub open_bus: &'a dyn Fn() -> Box<dyn Bus>,
}

/// The marker every report of a key's spend carries when the broker was not
/// read.
pub const THIS_HOST_ONLY: &str = "spend: this host only";

/// Runs `ccc budget`. With a key or a profile configured every form reads
/// the broker first, whether or not the bus is on; with it on, this host's
/// levels are published first, and the two forms that change a ledger or a
/// limits file publish the new level. `set` is refused, exit 1, when the bus
/// is on and the broker cannot be read. The bus is closed on every exit. Its
/// notes end the report, or go to `err` for `--json` and ahead of an error.
pub fn budget_with(
    ctx: &BudgetCtx<'_>,
    cmd: &BudgetCommand,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32> {
    match cmd {
        BudgetCommand::Set { name, .. } => {
            key_of(ctx.cfg, name)?;
        }
        BudgetCommand::Clear { name } => {
            account_of(ctx.cfg, name)?;
        }
        BudgetCommand::Show { .. } => {}
    }
    // With no key and no profile there is nothing to publish or read for;
    // only `show` gets here.
    if ctx.cfg.claude.api_keys.is_empty() && ctx.cfg.claude.profiles.is_empty() {
        let files = BTreeMap::new();
        return act(ctx, &crate::bus::NoBus, cmd, &Remote::Off, &files, out, err);
    }
    let bus = (ctx.open_bus)();
    let files = limits_files(ctx.cfg, ctx.limits, ctx.now);
    if let Some(me) = bus.identity() {
        put_levels(ctx.cfg, ctx.ledgers, &files, ctx.now, me, bus.as_ref());
    }
    let remote = bus.accounts();
    let code = act(ctx, bus.as_ref(), cmd, &remote, &files, out, err);
    let notes = bus.close();
    let code = match code {
        Ok(code) => code,
        Err(e) => {
            for note in &notes {
                writeln!(err, "note: {note}")?;
            }
            return Err(e);
        }
    };
    if let BudgetCommand::Show { json: true } = cmd {
        for note in &notes {
            writeln!(err, "note: {note}")?;
        }
        return Ok(code);
    }
    match &remote {
        Remote::Off => writeln!(out, "{THIS_HOST_ONLY}")?,
        // The reason is among the bus's notes, which follow.
        Remote::Unavailable(_) => writeln!(out, "{THIS_HOST_ONLY} (the broker could not be read)")?,
        Remote::Records(_) => {}
    }
    for note in &notes {
        writeln!(out, "note: {note}")?;
    }
    if let (BudgetCommand::Clear { .. }, Some(_)) = (cmd, bus.identity()) {
        if notes.is_empty() {
            writeln!(out, "published to the broker")?;
        } else {
            writeln!(
                out,
                "the publish may not have reached the broker: the flag is cleared on this host only"
            )?;
        }
    }
    Ok(code)
}

fn key_of<'c>(cfg: &'c Config, name: &str) -> Result<&'c ApiKeyConfig> {
    cfg.claude
        .api_keys
        .get(name)
        .with_context(|| format!("no API key named {name:?} in [claude.api_keys]"))
}

/// An account `ccc budget clear` can name.
enum Named<'c> {
    Key(&'c ApiKeyConfig),
    Profile,
}

fn account_of<'c>(cfg: &'c Config, name: &str) -> Result<Named<'c>> {
    if let Some(key) = cfg.claude.api_keys.get(name) {
        return Ok(Named::Key(key));
    }
    if cfg.claude.profiles.iter().any(|p| p == name) {
        return Ok(Named::Profile);
    }
    bail!("no API key named {name:?} in [claude.api_keys] and no profile of that name in [claude] profiles")
}

/// `cmd`'s own output, given the broker read's outcome and the limits
/// `files` it published.
fn act(
    ctx: &BudgetCtx<'_>,
    bus: &dyn Bus,
    cmd: &BudgetCommand,
    remote: &Remote,
    files: &BTreeMap<String, LimitsFile>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32> {
    let me = read_identity(ctx.cfg, bus);
    let read = remote_of(remote, &me);
    let records = read.records();
    Ok(match cmd {
        BudgetCommand::Show { json } => {
            let views = views(ctx.cfg, ctx.ledgers, ctx.now, read)?;
            let profiles = flags_in_force(files, records, ctx.now);
            if *json {
                let mut doc = serde_json::json!({
                    "remote": records.is_some(),
                    "api_keys": views,
                    "profiles": profiles,
                });
                if let Remote::Unavailable(why) = remote {
                    doc["broker_error"] = why.clone().into();
                }
                serde_json::to_writer_pretty(&mut *out, &doc)?;
                writeln!(out)?;
            } else {
                if views.is_empty() {
                    writeln!(out, "no API keys configured ([claude.api_keys])")?;
                }
                for (name, view) in &views {
                    write_view(out, name, view)?;
                }
                for (name, flags) in &profiles {
                    write_profile(out, name, flags)?;
                }
            }
            0
        }
        BudgetCommand::Set { name, reading } => {
            let key = key_of(ctx.cfg, name)?;
            match ctx.ledgers.set_spent(name, key, ctx.now, *reading, read) {
                Ok(done) => {
                    publish_level(bus, name, key, &done.ledger);
                    for note in &done.notes {
                        writeln!(out, "note: {note}")?;
                    }
                    let (month, adjust) = (&done.ledger.month, done.ledger.adjust_usd);
                    let target = done.target_usd();
                    if reading.at.is_some() && done.at < ctx.now {
                        writeln!(
                            out,
                            "{name}: {month} spent set to ${target:.2} as of now (${:.2} at {:.0} plus ${:.2} charged here since) (correction ${adjust:.2})",
                            done.spent_usd, done.at, done.after_usd
                        )?;
                    } else {
                        writeln!(
                            out,
                            "{name}: {month} spent set to ${target:.2} (correction ${adjust:.2})"
                        )?;
                    }
                    0
                }
                Err(e) if matches!(read, RemoteRead::Unavailable) => {
                    writeln!(err, "ccc budget set: {e:#}")?;
                    1
                }
                Err(e) => return Err(e),
            }
        }
        BudgetCommand::Clear { name } => {
            let seen = records.map_or(&[][..], |(r, _)| r);
            let (cleared_at, note, what) = match account_of(ctx.cfg, name)? {
                Named::Key(key) => {
                    let (ledger, note) = ctx.ledgers.clear(name, key, ctx.now, seen)?;
                    publish_level(bus, name, key, &ledger);
                    (ledger.cleared_at, note, "exhausted flag")
                }
                Named::Profile => {
                    let (file, note) = ctx.limits.clear(name, ctx.now, seen)?;
                    limits::publish(bus, name, &file);
                    (file.cleared_at, note, "exhausted flags")
                }
            };
            if let Some(note) = note {
                writeln!(out, "note: {note}")?;
            }
            let at = cleared_at.map(|t| t.to_string()).unwrap_or_default();
            writeln!(out, "{name}: {what} cleared as of {at}")?;
            0
        }
    })
}

/// A profile's flags in force, one line per bucket, or that it has none.
fn write_profile(
    out: &mut dyn Write,
    name: &str,
    flags: &BTreeMap<String, Exhausted>,
) -> Result<()> {
    if flags.is_empty() {
        writeln!(out, "{name}: exhausted: no")?;
    }
    for (bucket, e) in flags {
        writeln!(
            out,
            "{name}: {bucket} exhausted since {}{}{}",
            e.at,
            e.until.map(|u| format!(" until {u}")).unwrap_or_default(),
            e.message
                .as_deref()
                .map(|m| format!(": {m}"))
                .unwrap_or_default()
        )?;
    }
    Ok(())
}

fn write_view(out: &mut dyn Write, name: &str, view: &BudgetView) -> Result<()> {
    writeln!(
        out,
        "{name}: {} spent ${:.2} of ${:.2} (this host ${:.2}), reserve ${:.2}",
        view.month, view.spent_usd, view.budget_usd, view.local_usd, view.reserve_usd
    )?;
    writeln!(
        out,
        "  turns {}, unmeasured {}; in budget: {}",
        view.turns,
        view.unmeasured_turns,
        if view.in_budget() { "yes" } else { "no" }
    )?;
    let gap = view.spent_usd - view.pace_usd;
    writeln!(
        out,
        "  pace: ${:.2} now; line reaches ${:.2} at {:.0} (month ends {:.0}); ${:.2} {}",
        view.pace_usd,
        view.budget_usd - view.reserve_usd,
        view.pace_end,
        view.month_end,
        gap.abs(),
        if view.under_line() { "under" } else { "over" }
    )?;
    if let Some(c) = view.corrections.last() {
        let figure = match c.remaining_usd {
            Some(left) => format!("${left:.2} remaining (${:.2} spent)", c.spent_usd),
            None => format!("${:.2} spent", c.spent_usd),
        };
        writeln!(
            out,
            "  corrected: at {:.0} the Platform showed {figure}; entered {:.0} on this host",
            c.at, c.entered_at
        )?;
    }
    match &view.exhausted {
        None => writeln!(out, "  exhausted: no")?,
        Some(e) => writeln!(
            out,
            "  exhausted: since {}{}",
            e.at,
            e.message
                .as_deref()
                .map(|m| format!(": {m}"))
                .unwrap_or_default()
        )?,
    }
    if let Some(e) = &view.ledger_error {
        writeln!(out, "  ledger unreadable: {e}")?;
    }
    for i in &view.ignored {
        writeln!(
            out,
            "  ignored: {}/{} for period {}",
            i.publisher, i.host, i.period
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::{Recorded, RecordingBus};
    use std::sync::Arc;

    fn key(tz: &str) -> ApiKeyConfig {
        let mut key = ApiKeyConfig::new("/k", 420.0, &["*fable*"]);
        key.reserve_usd = 20.0;
        key.reset_tz = tz.to_string();
        key
    }

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn me() -> Identity {
        Identity {
            publisher: "ccc".to_string(),
            host: "atlas".to_string(),
        }
    }

    fn spend(publisher: &str, host: &str, period: &str, usd: f64) -> AccountSpend {
        AccountSpend::new(
            "team",
            AccountKind::ApiKey,
            publisher,
            host,
            period,
            usd,
            ts("2026-11-10T00:00:00Z"),
        )
    }

    fn flagged(mut s: AccountSpend, at: &str) -> AccountSpend {
        s.exhausted = Some(Exhausted::new(ts(at), None, Some("refused".into())));
        s
    }

    fn cleared(mut s: AccountSpend, at: &str) -> AccountSpend {
        s.cleared_at = Some(ts(at));
        s
    }

    const NOW: &str = "2026-11-10T14:03:11Z";

    fn spent(usd: f64) -> Reading {
        Reading {
            figure: Figure::Spent(usd),
            at: None,
        }
    }

    #[test]
    fn charge_accumulates_and_counts_unmeasured_turns() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().join("budget"));
        let k = key("UTC");
        l.charge("team", &k, ts(NOW), Some(1.25)).unwrap();
        l.charge("team", &k, ts(NOW), None).unwrap();
        l.charge("team", &k, ts(NOW), Some(f64::NAN)).unwrap();
        let ledger = l.charge("team", &k, ts(NOW), Some(0.5)).unwrap();
        assert_eq!(ledger.usd, 1.75);
        assert_eq!(ledger.turns, 4);
        assert_eq!(ledger.unmeasured_turns, 2);
        assert_eq!(ledger.month, "2026-11");
        assert_eq!(l.read("team", &k, ts(NOW)).unwrap(), ledger);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir.path().join("budget")), 0o700);
            assert_eq!(mode(&dir.path().join("budget/team.json")), 0o600);
        }
    }

    #[test]
    fn charge_unmeasured_counts_turns_and_leaves_usd() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        l.charge("team", &k, ts(NOW), Some(3.5)).unwrap();
        let ledger = l.charge_unmeasured("team", &k, ts(NOW), 4).unwrap();
        assert_eq!(
            (
                ledger.month.as_str(),
                ledger.usd,
                ledger.turns,
                ledger.unmeasured_turns
            ),
            ("2026-11", 3.5, 5, 4)
        );
        assert_eq!(l.read("team", &k, ts(NOW)).unwrap(), ledger);
    }

    #[test]
    fn charge_unmeasured_starts_another_month_from_empty() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        l.charge("team", &k, ts("2026-10-20T00:00:00Z"), Some(7.0))
            .unwrap();
        let ledger = l.charge_unmeasured("team", &k, ts(NOW), 2).unwrap();
        assert_eq!(
            (
                ledger.month.as_str(),
                ledger.usd,
                ledger.turns,
                ledger.unmeasured_turns
            ),
            ("2026-11", 0.0, 2, 2)
        );
    }

    #[test]
    fn charge_unmeasured_refuses_a_damaged_ledger() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        std::fs::write(dir.path().join("team.json"), "{not json").unwrap();
        let err = l.charge_unmeasured("team", &k, ts(NOW), 1).unwrap_err();
        assert!(format!("{err:#}").contains("damaged"), "{err:#}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("team.json")).unwrap(),
            "{not json"
        );
    }

    #[test]
    fn month_rollover_in_reset_tz_resets_figure_flag_and_clear() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("America/New_York");
        // 03:00 UTC on the 1st is still October in New York.
        let before = ts("2026-11-01T03:00:00Z");
        l.charge("team", &k, before, Some(10.0)).unwrap();
        l.mark_exhausted("team", &k, before, Some("inv".into()), "refused")
            .unwrap();
        l.clear("team", &k, before, &[]).unwrap();
        l.mark_exhausted("team", &k, before, None, "again").unwrap();
        let october = l.read("team", &k, before).unwrap();
        assert_eq!(october.month, "2026-10");
        assert_eq!(october.usd, 10.0);
        assert!(october.exhausted.is_some() && october.cleared_at.is_some());

        let after = ts("2026-11-01T05:00:00Z");
        let fresh = l.read("team", &k, after).unwrap();
        assert_eq!(fresh, Ledger::empty("2026-11".into(), after));
        let charged = l.charge("team", &k, after, Some(2.0)).unwrap();
        assert_eq!(
            (charged.month.as_str(), charged.usd, charged.turns),
            ("2026-11", 2.0, 1)
        );
        assert!(charged.exhausted.is_none() && charged.cleared_at.is_none());
    }

    #[test]
    fn two_threads_charging_at_once_both_land() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    for _ in 0..25 {
                        l.charge("team", &k, ts(NOW), Some(1.0)).unwrap();
                    }
                });
            }
        });
        let ledger = l.read("team", &k, ts(NOW)).unwrap();
        assert_eq!((ledger.usd, ledger.turns), (50.0, 50));
    }

    #[test]
    fn a_damaged_ledger_is_reported_not_fatal_and_set_rewrites_it() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        std::fs::write(dir.path().join("team.json"), "{not json").unwrap();
        let err = l.charge("team", &k, ts(NOW), Some(1.0)).unwrap_err();
        assert!(format!("{err:#}").contains("damaged"), "{err:#}");
        assert!(l.read("team", &k, ts(NOW)).is_err());

        let cfg = config_with(&k);
        let v = views(&cfg, &l, ts(NOW), RemoteRead::Off).unwrap();
        let team = &v["team"];
        assert_eq!(team.local_usd, 0.0);
        assert!(team.ledger_error.as_deref().unwrap().contains("damaged"));
        assert!(!team.in_budget(), "unknown spend is not in budget");

        let ledger = l
            .set_spent("team", &k, ts(NOW), spent(12.5), RemoteRead::Off)
            .unwrap()
            .ledger;
        assert_eq!(ledger.figure(), 12.5);
        assert_eq!(l.read("team", &k, ts(NOW)).unwrap().figure(), 12.5);
        assert!(views(&cfg, &l, ts(NOW), RemoteRead::Off).unwrap()["team"].in_budget());
    }

    #[test]
    fn set_reconciles_the_all_hosts_total_and_refuses_without_the_broker() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        l.charge("team", &k, ts(NOW), Some(30.0)).unwrap();
        let remote = vec![
            spend("ccc", "atlas", "2026-11", 999.0), // this host's own copy
            spend("ccc", "borg", "2026-11", 50.0),
            spend("brenn", "atlas", "2026-11", 20.0),
            spend("ccc", "borg", "2026-10", 400.0),
        ];
        let err = l
            .set_spent("team", &k, ts(NOW), spent(100.0), RemoteRead::Unavailable)
            .unwrap_err();
        assert!(format!("{err:#}").contains("could not be read"));
        assert_eq!(l.read("team", &k, ts(NOW)).unwrap().adjust_usd, 0.0);

        let ledger = l
            .set_spent(
                "team",
                &k,
                ts(NOW),
                spent(90.0),
                RemoteRead::Records(remote.as_slice(), &me()),
            )
            .unwrap()
            .ledger;
        assert_eq!(ledger.adjust_usd, -10.0);
        let v = view(
            "team",
            &k,
            0.0,
            ts(NOW),
            Ok(ledger),
            RemoteRead::Records(remote.as_slice(), &me()),
        )
        .unwrap();
        assert_eq!(v.spent_usd, 90.0);
        assert!(l
            .set_spent("team", &k, ts(NOW), spent(-1.0), RemoteRead::Off)
            .is_err());
    }

    fn reading(figure: Figure, at: &str) -> Reading {
        Reading {
            figure,
            at: Some(ts(at)),
        }
    }

    #[test]
    fn charge_stamps_measured_turns_and_rollover_empties_charges_and_corrections() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        l.charge("team", &k, ts("2026-11-10T10:00:00Z"), Some(1.5))
            .unwrap();
        l.charge("team", &k, ts("2026-11-10T11:00:00Z"), None)
            .unwrap();
        let ledger = l
            .charge("team", &k, ts("2026-11-10T12:00:00Z"), Some(2.0))
            .unwrap();
        assert_eq!(
            ledger.charges,
            vec![
                Charge {
                    at: ts("2026-11-10T10:00:00Z"),
                    usd: 1.5
                },
                Charge {
                    at: ts("2026-11-10T12:00:00Z"),
                    usd: 2.0
                },
            ]
        );
        l.set_spent("team", &k, ts(NOW), spent(5.0), RemoteRead::Off)
            .unwrap();
        assert_eq!(l.read("team", &k, ts(NOW)).unwrap().corrections.len(), 1);

        let december = ts("2026-12-01T00:00:01Z");
        let fresh = l.read("team", &k, december).unwrap();
        assert!(fresh.charges.is_empty() && fresh.corrections.is_empty());
        let charged = l.charge("team", &k, december, Some(0.25)).unwrap();
        assert_eq!(
            charged.charges,
            vec![Charge {
                at: december,
                usd: 0.25
            }]
        );
        assert!(charged.corrections.is_empty());
    }

    #[test]
    fn a_ledger_without_charges_or_corrections_reads_and_charges() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        std::fs::create_dir_all(dir.path()).unwrap();
        std::fs::write(
            dir.path().join("team.json"),
            r#"{"v":1,"month":"2026-11","usd":12.0,"turns":3,"unmeasured_turns":0,
                "adjust_usd":0.5,"exhausted":null,"cleared_at":null,
                "updated_at":"2026-11-09T00:00:00Z"}"#,
        )
        .unwrap();
        let old = l.read("team", &k, ts(NOW)).unwrap();
        assert_eq!((old.usd, old.figure()), (12.0, 12.5));
        assert!(old.charges.is_empty() && old.corrections.is_empty());
        let charged = l.charge("team", &k, ts(NOW), Some(1.0)).unwrap();
        assert_eq!((charged.usd, charged.turns), (13.0, 4));
        assert_eq!(
            charged.charges,
            vec![Charge {
                at: ts(NOW),
                usd: 1.0
            }]
        );
        let text = std::fs::read_to_string(dir.path().join("team.json")).unwrap();
        assert!(text.contains("\"charges\""), "{text}");
    }

    #[test]
    fn set_at_a_time_adds_this_hosts_later_charges_and_records_the_correction() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        l.charge("team", &k, ts("2026-11-10T13:00:00Z"), Some(4.0))
            .unwrap();
        // Stamped at T: not after it.
        l.charge("team", &k, ts("2026-11-10T13:30:00Z"), Some(2.0))
            .unwrap();
        // Ended after T: counted whole, the part before T included.
        l.charge("team", &k, ts("2026-11-10T13:45:00Z"), Some(3.0))
            .unwrap();
        l.charge("team", &k, ts("2026-11-10T14:00:00Z"), Some(1.0))
            .unwrap();
        let remote = vec![spend("ccc", "borg", "2026-11", 50.0)];
        let done = l
            .set_spent(
                "team",
                &k,
                ts(NOW),
                reading(Figure::Spent(100.0), "2026-11-10T13:30:00Z"),
                RemoteRead::Records(remote.as_slice(), &me()),
            )
            .unwrap();
        assert_eq!(done.at, ts("2026-11-10T13:30:00Z"));
        assert_eq!((done.spent_usd, done.after_usd), (100.0, 4.0));
        assert_eq!(done.target_usd(), 104.0);
        // 104 now = 50 on borg + this host's 10 measured + the correction.
        assert_eq!(done.ledger.adjust_usd, 44.0);
        assert_eq!(
            done.ledger.corrections,
            vec![Correction {
                entered_at: ts(NOW),
                at: ts("2026-11-10T13:30:00Z"),
                spent_usd: 100.0,
                remaining_usd: None,
                adjust_usd: 44.0,
            }]
        );
        assert!(done.notes.is_empty(), "{:?}", done.notes);
        let v = view(
            "team",
            &k,
            0.0,
            ts(NOW),
            Ok(done.ledger),
            RemoteRead::Records(remote.as_slice(), &me()),
        )
        .unwrap();
        assert_eq!(v.spent_usd, 104.0);
        assert_eq!(v.corrections.len(), 1);

        // A later reading replaces the earlier one's effect.
        let done = l
            .set_spent("team", &k, ts(NOW), spent(80.0), RemoteRead::Off)
            .unwrap();
        assert_eq!(done.ledger.figure(), 80.0);
        assert_eq!(done.ledger.corrections.len(), 2);
        assert_eq!(done.ledger.corrections[1].at, ts(NOW));
    }

    #[test]
    fn set_converts_remaining_and_refuses_readings_it_cannot_place() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        let set = |r: Reading| l.set_spent("team", &k, ts(NOW), r, RemoteRead::Off);
        let remaining = |usd: f64| Reading {
            figure: Figure::Remaining(usd),
            at: None,
        };

        let done = set(remaining(386.92)).unwrap();
        approx(done.spent_usd, 420.0 - 386.92);
        let c = done.ledger.corrections.last().copied().unwrap();
        assert_eq!(c.remaining_usd, Some(386.92));
        approx(c.spent_usd, 33.08);
        // Overage: the Platform shows a negative remaining figure.
        assert_eq!(set(remaining(-5.0)).unwrap().spent_usd, 425.0);
        let err = format!("{:#}", set(remaining(420.01)).unwrap_err());
        assert!(
            err.contains("--remaining $420.01 is above team's budget_usd $420.00"),
            "{err}"
        );
        assert!(set(remaining(f64::NAN)).is_err());

        let err = format!(
            "{:#}",
            set(reading(Figure::Spent(1.0), "2026-11-10T14:03:12Z")).unwrap_err()
        );
        assert!(err.contains("is after now"), "{err}");
        let err = format!(
            "{:#}",
            set(reading(Figure::Spent(1.0), "2026-10-31T23:59:59Z")).unwrap_err()
        );
        assert!(
            err.contains("is before team's month 2026-11 began"),
            "{err}"
        );
        set(reading(Figure::Spent(1.0), "2026-11-01T00:00:00Z")).unwrap();
        // Refusals change nothing.
        assert_eq!(l.read("team", &k, ts(NOW)).unwrap().corrections.len(), 3);

        // The month's start is in reset_tz.
        let ny = key("America/New_York");
        let at_ny = |at: &str| {
            l.set_spent(
                "ny",
                &ny,
                ts(NOW),
                reading(Figure::Spent(1.0), at),
                RemoteRead::Off,
            )
        };
        assert!(at_ny("2026-11-01T03:59:59Z").is_err());
        at_ny("2026-11-01T04:00:00Z").unwrap();
    }

    #[test]
    fn set_notes_other_hosts_charged_since_the_reading_and_untimed_spend() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        let at = "2026-11-10T12:00:00Z";
        let updated = |mut s: AccountSpend, t: &str| {
            s.updated_at = ts(t);
            s
        };
        let remote = vec![
            updated(spend("ccc", "borg", "2026-11", 5.0), "2026-11-10T13:00:00Z"),
            updated(spend("brenn", "zeus", "2026-11", 7.0), at),
            updated(
                spend("ccc", "atlas", "2026-11", 9.0),
                "2026-11-10T13:00:00Z",
            ),
            updated(spend("ccc", "hera", "2026-10", 9.0), "2026-11-10T13:00:00Z"),
            // A host with no turns this month whose record changed after the
            // reading.
            to_account_spend(
                "team",
                &k,
                &l.read("never", &k, ts(NOW)).unwrap(),
                &Identity {
                    publisher: "ccc".into(),
                    host: "idle".into(),
                },
            ),
        ];
        assert!(remote[4].updated_at > ts(at), "{:?}", remote[4]);
        let with = RemoteRead::Records(remote.as_slice(), &me());
        let done = l
            .set_spent("team", &k, ts(NOW), reading(Figure::Spent(20.0), at), with)
            .unwrap();
        assert_eq!(
            done.notes,
            vec![
                "ccc/borg has charged team since 2026-11-10T12:00:00Z (its record changed at \
                 2026-11-10T13:00:00Z); its spend after 2026-11-10T12:00:00Z is not known here \
                 and is not counted"
                    .to_string()
            ]
        );
        // Without --at no record is after the reading.
        let done = l.set_spent("team", &k, ts(NOW), spent(20.0), with).unwrap();
        assert!(done.notes.is_empty(), "{:?}", done.notes);

        // A ledger with spend no charge accounts for: noted when the reading
        // precedes the first timed charge.
        std::fs::write(
            dir.path().join("old.json"),
            r#"{"v":1,"month":"2026-11","usd":12.0,"turns":3,"unmeasured_turns":0,
                "adjust_usd":0.0,"exhausted":null,"cleared_at":null,
                "updated_at":"2026-11-09T00:00:00Z"}"#,
        )
        .unwrap();
        let set_old = |at: Option<&str>| {
            l.set_spent(
                "old",
                &k,
                ts(NOW),
                Reading {
                    figure: Figure::Spent(20.0),
                    at: at.map(ts),
                },
                RemoteRead::Off,
            )
            .unwrap()
            .notes
        };
        let untimed = "old's turns before 2026-11-10T13:00:00Z were charged by an earlier ccc \
                       without times; they are counted as before 2026-11-10T12:00:00Z";
        // No timed charge yet: every untimed turn is before now.
        assert_eq!(
            set_old(Some(at)),
            vec![untimed.replace("2026-11-10T13:00:00Z", "2026-11-10T14:03:11Z")]
        );
        assert!(set_old(None).is_empty());
        l.charge("old", &k, ts("2026-11-10T13:00:00Z"), Some(1.0))
            .unwrap();
        assert_eq!(set_old(Some(at)), vec![untimed.to_string()]);
        assert!(set_old(Some("2026-11-10T13:00:00Z")).is_empty());
        // All spend timed: no note.
        let k2 = key("UTC");
        l.charge("new", &k2, ts("2026-11-10T13:00:00Z"), Some(1.0))
            .unwrap();
        let notes = l
            .set_spent(
                "new",
                &k2,
                ts(NOW),
                reading(Figure::Spent(2.0), at),
                RemoteRead::Off,
            )
            .unwrap()
            .notes;
        assert!(notes.is_empty(), "{notes:?}");
    }

    #[test]
    fn clear_sets_cleared_at_and_steps_past_a_flag_ahead_of_the_clock() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        l.mark_exhausted("team", &k, ts(NOW), Some("inv".into()), "refused")
            .unwrap();
        let (ledger, note) = l.clear("team", &k, ts(NOW), &[]).unwrap();
        assert!(ledger.exhausted.is_none());
        assert_eq!(ledger.cleared_at, Some(ts(NOW)));
        assert!(note.is_none());

        let ahead = vec![flagged(
            spend("ccc", "borg", "2026-11", 1.0),
            "2026-11-10T14:05:00Z",
        )];
        let (ledger, note) = l.clear("team", &k, ts(NOW), &ahead).unwrap();
        assert_eq!(ledger.cleared_at, Some(ts("2026-11-10T14:05:01Z")));
        assert!(note.unwrap().contains("ahead of this host's clock"));
        let v = view(
            "team",
            &k,
            0.0,
            ts(NOW),
            Ok(ledger),
            RemoteRead::Records(ahead.as_slice(), &me()),
        )
        .unwrap();
        assert!(v.exhausted.is_none());
    }

    #[test]
    fn the_ledger_maps_to_account_spend_field_for_field() {
        let k = key("UTC");
        let ledger = Ledger {
            v: 1,
            month: "2026-11".into(),
            usd: 137.42,
            turns: 212,
            unmeasured_turns: 3,
            adjust_usd: 2.58,
            exhausted: Some(Exhausted::new(
                ts(NOW),
                Some("inv".into()),
                Some("m".into()),
            )),
            cleared_at: Some(ts("2026-11-09T00:00:00Z")),
            updated_at: ts(NOW),
            charges: Vec::new(),
            corrections: Vec::new(),
        };
        let s = to_account_spend("team", &k, &ledger, &me());
        assert_eq!(s.account, "team");
        assert_eq!(s.account_kind, AccountKind::ApiKey);
        assert_eq!((s.publisher.as_str(), s.host.as_str()), ("ccc", "atlas"));
        assert_eq!(s.period, "2026-11");
        assert_eq!(s.usd, 140.0);
        assert_eq!(s.turns, Some(212));
        assert_eq!(s.unmeasured_turns, Some(3));
        assert_eq!(s.budget_usd, Some(420.0));
        assert_eq!(s.exhausted, ledger.exhausted);
        assert_eq!(s.cleared_at, ledger.cleared_at);
        assert_eq!(s.updated_at, ledger.updated_at);
    }

    fn local(usd: f64) -> Ledger {
        let mut l = Ledger::empty("2026-11".into(), ts(NOW));
        l.usd = usd;
        l
    }

    #[test]
    fn view_sums_other_hosts_for_the_current_period_only() {
        let k = key("UTC");
        let remote = vec![
            spend("ccc", "atlas", "2026-11", 500.0),
            spend("ccc", "borg", "2026-11", 40.0),
            spend("brenn", "atlas", "2026-11", 2.5),
            spend("ccc", "borg", "2026-10", 300.0),
        ];
        let v = view(
            "team",
            &k,
            0.0,
            ts(NOW),
            Ok(local(10.0)),
            RemoteRead::Records(remote.as_slice(), &me()),
        )
        .unwrap();
        assert_eq!(v.spent_usd, 52.5);
        assert_eq!(v.local_usd, 10.0);
        assert!(v.remote);
        assert!(v.in_budget());
        assert_eq!(
            v.ignored,
            vec![Ignored {
                publisher: "ccc".into(),
                host: "borg".into(),
                period: "2026-10".into()
            }]
        );
        let near = vec![spend("ccc", "borg", "2026-11", 390.0)];
        let v = view(
            "team",
            &k,
            0.0,
            ts(NOW),
            Ok(local(10.0)),
            RemoteRead::Records(near.as_slice(), &me()),
        )
        .unwrap();
        assert!(!v.in_budget(), "400 is not below 420 - 20");
    }

    #[test]
    fn a_flag_from_another_publisher_exhausts_and_a_newer_clear_lifts_it() {
        let k = key("UTC");
        let flag = flagged(spend("brenn", "x", "2026-11", 0.0), "2026-11-10T10:00:00Z");
        let v = view(
            "team",
            &k,
            0.0,
            ts(NOW),
            Ok(local(0.0)),
            RemoteRead::Records(std::slice::from_ref(&flag), &me()),
        )
        .unwrap();
        assert!(v.exhausted.is_some());
        assert!(!v.in_budget());

        let clear = cleared(spend("ccc", "borg", "2026-11", 0.0), "2026-11-10T11:00:00Z");
        let both = vec![flag.clone(), clear];
        let v = view(
            "team",
            &k,
            0.0,
            ts(NOW),
            Ok(local(0.0)),
            RemoteRead::Records(both.as_slice(), &me()),
        )
        .unwrap();
        assert!(v.exhausted.is_none());

        let last_month = vec![flagged(
            spend("brenn", "x", "2026-10", 0.0),
            "2026-10-31T10:00:00Z",
        )];
        let v = view(
            "team",
            &k,
            0.0,
            ts(NOW),
            Ok(local(0.0)),
            RemoteRead::Records(last_month.as_slice(), &me()),
        )
        .unwrap();
        assert!(v.exhausted.is_none());
        assert_eq!(v.spent_usd, 0.0);
    }

    #[test]
    fn remote_unavailable_yields_the_local_figure() {
        let k = key("UTC");
        let v = view("team", &k, 0.0, ts(NOW), Ok(local(7.0)), RemoteRead::Off).unwrap();
        assert_eq!((v.spent_usd, v.remote), (7.0, false));
    }

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "{a} != {b}");
    }

    #[test]
    fn the_pace_line_runs_from_the_month_start_to_its_end_less_the_offset() {
        // 420 budget less 20 reserve: 400 spendable over November's 720 h.
        let k = key("UTC");
        let at = |earlier_h: f64, now: &str| pace_line(&k, earlier_h, ts(now)).unwrap();

        let start = at(0.0, "2026-11-01T00:00:00Z");
        assert_eq!(start.pace_usd, 0.0);
        assert_eq!(start.month_end, ts("2026-12-01T00:00:00Z"));
        assert_eq!(start.pace_end, ts("2026-12-01T00:00:00Z"));
        approx(at(0.0, "2026-11-16T00:00:00Z").pace_usd, 200.0);

        // A 24 h offset ends the line a day early and raises it meanwhile.
        let early = at(24.0, "2026-11-16T00:00:00Z");
        assert_eq!(early.pace_end, ts("2026-11-30T00:00:00Z"));
        assert_eq!(early.month_end, ts("2026-12-01T00:00:00Z"));
        approx(early.pace_usd, 400.0 * 360.0 / 696.0);
        assert_eq!(at(24.0, "2026-11-30T00:00:00Z").pace_usd, 400.0);
        assert_eq!(at(24.0, "2026-11-30T12:00:00Z").pace_usd, 400.0);
        assert!(at(0.0, "2026-11-30T23:59:59Z").pace_usd < 400.0);
        assert_eq!(at(671.9, "2026-11-28T00:00:00Z").pace_usd, 400.0);

        // The reserve is not on the line.
        let mut no_reserve = key("UTC");
        no_reserve.reserve_usd = 0.0;
        approx(
            pace_line(&no_reserve, 0.0, ts("2026-11-16T00:00:00Z"))
                .unwrap()
                .pace_usd,
            210.0,
        );
    }

    #[test]
    fn the_pace_line_follows_the_zoned_month_through_a_dst_change() {
        // New York's November 2026 starts in EDT and ends in EST: 721 h.
        let k = key("America/New_York");
        let start = pace_line(&k, 0.0, ts("2026-11-01T04:00:00Z")).unwrap();
        assert_eq!(start.pace_usd, 0.0);
        assert_eq!(start.month_end, ts("2026-12-01T05:00:00Z"));
        let mid = pace_line(&k, 0.0, ts("2026-11-16T04:30:00Z")).unwrap();
        approx(mid.pace_usd, 200.0);
        // Before the zone's month starts it is still October there.
        let october = pace_line(&k, 0.0, ts("2026-11-01T03:00:00Z")).unwrap();
        assert_eq!(october.month_end, ts("2026-11-01T04:00:00Z"));
    }

    #[test]
    fn under_line_and_on_pace_read_the_line_the_budget_and_the_broker() {
        let k = key("UTC");
        let mid = "2026-11-16T00:00:00Z";
        let at = |spent: f64, read: RemoteRead<'_>| {
            view(
                "team",
                &k,
                0.0,
                ts(mid),
                Ok(Ledger {
                    usd: spent,
                    ..Ledger::empty("2026-11".into(), ts(mid))
                }),
                read,
            )
            .unwrap()
        };
        let line = at(0.0, RemoteRead::Off).pace_usd;
        approx(line, 200.0);

        let equal = at(line, RemoteRead::Off);
        assert!(!equal.under_line());
        assert!(!equal.on_pace());
        assert!(equal.in_budget());
        assert_eq!(
            equal.pace_reason(),
            format!("over its pace line: ${line:.2} of ${line:.2}")
        );

        let below = at(line - 0.01, RemoteRead::Off);
        assert!(below.under_line());
        assert!(below.on_pace());
        assert!(!below.broker_unreadable);
        assert!(!below.remote);

        let unread = at(1.0, RemoteRead::Unavailable);
        assert!(unread.broker_unreadable);
        assert!(!unread.remote);
        assert!(unread.under_line() && unread.in_budget());
        assert!(!unread.on_pace());
        assert_eq!(
            unread.pace_reason(),
            "spend on other hosts unknown (the broker could not be read)"
        );

        let records = Vec::new();
        let read = at(1.0, RemoteRead::Records(&records, &me()));
        assert!(read.remote && !read.broker_unreadable);
        assert!(read.on_pace());

        // Not in budget: never on pace, whatever the line.
        let mut flagged_view = at(1.0, RemoteRead::Off);
        flagged_view.exhausted = Some(Exhausted::new(ts(mid), None, None));
        assert!(flagged_view.under_line());
        assert!(!flagged_view.on_pace());
        let mut spent_out = at(400.0, RemoteRead::Off);
        spent_out.pace_usd = 500.0;
        assert!(spent_out.under_line() && !spent_out.in_budget());
        assert!(!spent_out.on_pace());
    }

    #[test]
    fn each_view_takes_the_offset_from_tuning() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let mut cfg = config_with(&key("UTC"));
        let mid = ts("2026-11-16T00:00:00Z");
        let v = views(&cfg, &l, mid, RemoteRead::Off).unwrap();
        assert_eq!(v["team"].pace_end, ts("2026-12-01T00:00:00Z"));
        cfg.tuning = cfg.tuning.overlay(&crate::tuning::TuningLayer {
            accounts: BTreeMap::from([(
                "team".to_string(),
                crate::tuning::AccountLayer {
                    pace_end_earlier_h: Some(24.0),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        });
        let v = views(&cfg, &l, mid, RemoteRead::Off).unwrap();
        assert_eq!(v["team"].pace_end, ts("2026-11-30T00:00:00Z"));
        approx(v["team"].pace_usd, 400.0 * 360.0 / 696.0);
    }

    /// A config with key `team`, reading records as `ccc/atlas`.
    fn config_with(k: &ApiKeyConfig) -> Config {
        let mut cfg = Config::default();
        cfg.bus.host = Some("atlas".into());
        cfg.claude.api_keys.insert("team".into(), k.clone());
        cfg
    }

    #[test]
    fn budget_command_shows_sets_and_clears_on_this_host() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        let cfg = config_with(&k);
        let open_bus = || -> Box<dyn Bus> { Box::new(crate::bus::NoBus) };
        let ctx = BudgetCtx {
            cfg: &cfg,
            ledgers: &l,
            limits: &Limits::at(l.dir.join("limits")),
            now: ts(NOW),
            open_bus: &open_bus,
        };
        let run = |cmd: BudgetCommand| {
            let mut out = Vec::new();
            let code = budget_with(&ctx, &cmd, &mut out, &mut Vec::new()).unwrap();
            assert_eq!(code, 0);
            String::from_utf8(out).unwrap()
        };
        l.charge("team", &k, ts(NOW), Some(137.42)).unwrap();
        l.charge("team", &k, ts(NOW), None).unwrap();
        l.mark_exhausted("team", &k, ts(NOW), None, "credit balance is too low")
            .unwrap();

        let text = run(BudgetCommand::Show { json: false });
        assert!(
            text.contains("team: 2026-11 spent $137.42 of $420.00"),
            "{text}"
        );
        assert!(
            text.contains("turns 2, unmeasured 1; in budget: no"),
            "{text}"
        );
        assert!(text.contains("exhausted: since"), "{text}");
        assert!(text.ends_with("spend: this host only\n"), "{text}");

        let json: serde_json::Value =
            serde_json::from_str(&run(BudgetCommand::Show { json: true })).unwrap();
        assert_eq!(json["remote"], false);
        assert_eq!(json["api_keys"]["team"]["spent_usd"], 137.42);
        assert_eq!(json["api_keys"]["team"]["unmeasured_turns"], 1);
        assert!(json["api_keys"]["team"]["exhausted"]["at"].is_string());

        let text = run(BudgetCommand::Clear {
            name: "team".into(),
        });
        assert!(text.contains("team: exhausted flag cleared"), "{text}");
        let text = run(BudgetCommand::Set {
            name: "team".into(),
            reading: spent(150.0),
        });
        assert!(text.contains("correction $12.58"), "{text}");
        let text = run(BudgetCommand::Show { json: false });
        assert!(text.contains("spent $150.00"), "{text}");
        assert!(text.contains("exhausted: no"), "{text}");

        // With the bus off a rejected figure is an error, not a refusal.
        let before = l.read("team", &k, ts(NOW)).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let result = budget_with(
            &ctx,
            &BudgetCommand::Set {
                name: "team".into(),
                reading: spent(-1.0),
            },
            &mut out,
            &mut err,
        );
        assert!(format!("{:#}", result.unwrap_err()).contains("--spent must be"));
        assert!(out.is_empty() && err.is_empty());
        assert_eq!(l.read("team", &k, ts(NOW)).unwrap(), before);

        let mut out = Vec::new();
        let err = budget_with(
            &ctx,
            &BudgetCommand::Clear {
                name: "nope".into(),
            },
            &mut out,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("no API key named"));
    }

    #[test]
    fn budget_shows_the_pace_line_and_the_latest_correction_and_sets_at_a_time() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = ApiKeyConfig::new("/k", 555.0, &["*"]);
        let mut cfg = config_with(&k);
        cfg.tuning = cfg.tuning.overlay(&crate::tuning::TuningLayer {
            accounts: BTreeMap::from([(
                "team".to_string(),
                crate::tuning::AccountLayer {
                    pace_end_earlier_h: Some(24.0),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        });
        let open_bus = || -> Box<dyn Bus> { Box::new(crate::bus::NoBus) };
        let ctx = BudgetCtx {
            cfg: &cfg,
            ledgers: &l,
            limits: &Limits::at(l.dir.join("limits")),
            now: ts("2026-12-09T21:41:00Z"),
            open_bus: &open_bus,
        };
        let run = |cmd: BudgetCommand| {
            let mut out = Vec::new();
            let code = budget_with(&ctx, &cmd, &mut out, &mut Vec::new()).unwrap();
            assert_eq!(code, 0);
            String::from_utf8(out).unwrap()
        };
        l.charge("team", &k, ts("2026-12-09T10:00:00Z"), Some(160.0))
            .unwrap();
        l.charge("team", &k, ts("2026-12-09T21:35:00Z"), Some(1.0))
            .unwrap();

        let line = "  pace: $164.71 now; line reaches $555.00 at 2026-12-31T00:00:00Z \
                    (month ends 2027-01-01T00:00:00Z); ";
        let text = run(BudgetCommand::Show { json: false });
        assert!(text.contains(&format!("{line}$3.71 under\n")), "{text}");
        assert!(!text.contains("corrected:"), "{text}");

        let text = run(BudgetCommand::Set {
            name: "team".into(),
            reading: reading(Figure::Remaining(387.92), "2026-12-09T21:30:00Z"),
        });
        assert_eq!(
            text,
            "team: 2026-12 spent set to $168.08 as of now ($167.08 at 2026-12-09T21:30:00Z \
             plus $1.00 charged here since) (correction $7.08)\nspend: this host only\n"
        );
        let text = run(BudgetCommand::Show { json: false });
        assert!(text.contains(&format!("{line}$3.37 over\n")), "{text}");
        assert!(
            text.contains(
                "  corrected: at 2026-12-09T21:30:00Z the Platform showed $387.92 remaining \
                 ($167.08 spent); entered 2026-12-09T21:41:00Z on this host\n"
            ),
            "{text}"
        );

        // An --at of now reads as a plain set; the line shows the latest entry.
        let text = run(BudgetCommand::Set {
            name: "team".into(),
            reading: reading(Figure::Spent(170.0), "2026-12-09T21:41:00Z"),
        });
        assert!(
            text.starts_with("team: 2026-12 spent set to $170.00 (correction $9.00)\n"),
            "{text}"
        );
        let text = run(BudgetCommand::Show { json: false });
        assert!(
            text.contains(
                "  corrected: at 2026-12-09T21:41:00Z the Platform showed $170.00 spent; \
                 entered 2026-12-09T21:41:00Z on this host\n"
            ),
            "{text}"
        );

        let json: serde_json::Value =
            serde_json::from_str(&run(BudgetCommand::Show { json: true })).unwrap();
        let team = &json["api_keys"]["team"];
        approx(
            team["pace_usd"].as_f64().unwrap(),
            555.0 * (213.0 + 41.0 / 60.0) / 720.0,
        );
        assert_eq!(team["pace_end"], "2026-12-31T00:00:00Z");
        assert_eq!(team["month_end"], "2027-01-01T00:00:00Z");
        assert_eq!(team["broker_unreadable"], false);
        let corrections = team["corrections"].as_array().unwrap();
        assert_eq!(corrections.len(), 2);
        assert_eq!(corrections[0]["at"], "2026-12-09T21:30:00Z");
        assert_eq!(corrections[0]["remaining_usd"], 387.92);
        assert_eq!(corrections[1]["remaining_usd"], serde_json::Value::Null);
        assert_eq!(corrections[1]["spent_usd"], 170.0);
    }

    #[test]
    fn budget_command_with_no_keys_says_so_without_opening_the_bus() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let mut cfg = Config::default();
        cfg.claude.profiles.clear();
        let open_bus = || -> Box<dyn Bus> { panic!("the bus was opened with no key") };
        let ctx = BudgetCtx {
            cfg: &cfg,
            ledgers: &l,
            limits: &Limits::at(l.dir.join("limits")),
            now: ts(NOW),
            open_bus: &open_bus,
        };
        let run = |cmd: BudgetCommand| {
            let mut out = Vec::new();
            let code = budget_with(&ctx, &cmd, &mut out, &mut Vec::new());
            (code, String::from_utf8(out).unwrap())
        };
        let (code, text) = run(BudgetCommand::Show { json: false });
        assert_eq!(code.unwrap(), 0);
        assert_eq!(text, "no API keys configured ([claude.api_keys])\n");
        let (code, json) = run(BudgetCommand::Show { json: true });
        assert_eq!(code.unwrap(), 0);
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "remote": false, "api_keys": {}, "profiles": {} })
        );
        let (code, _) = run(BudgetCommand::Clear {
            name: "team".into(),
        });
        let err = format!("{:#}", code.unwrap_err());
        assert!(
            err.contains("no API key named") && err.contains("no profile"),
            "{err}"
        );
    }

    fn profile_flag(at: &str, until: &str) -> Exhausted {
        let mut e = Exhausted::new(ts(at), Some("inv".into()), Some("Fable limit".into()));
        e.until = Some(ts(until));
        e.kind = Some("seven_day_overage_included".into());
        e
    }

    fn subscription(publisher: &str, host: &str) -> AccountSpend {
        AccountSpend::new(
            "team01",
            AccountKind::Subscription,
            publisher,
            host,
            limits::PERIOD,
            0.0,
            ts(NOW),
        )
    }

    #[test]
    fn budget_show_lists_profiles_with_and_without_flags_when_no_key_is_configured() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let mut cfg = Config::default();
        cfg.bus.host = Some("atlas".into());
        cfg.claude.profiles = vec!["team01".into(), "team02".into()];
        Limits::at(l.dir.join("limits"))
            .raise(
                "team01",
                limits::FABLE,
                profile_flag(NOW, "2026-11-13T04:00:00Z"),
                ts(NOW),
            )
            .unwrap();
        let mut zeus = subscription("ccc", "zeus");
        zeus.exhausted_buckets.insert(
            limits::FIVE_HOUR.into(),
            profile_flag(NOW, "2026-11-10T18:00:00Z"),
        );
        let bus = Arc::new(RecordingBus::new(
            "ccc",
            "atlas",
            Remote::Records(vec![zeus]),
        ));

        let (code, text, _) = run_on(&cfg, &l, &bus, BudgetCommand::Show { json: false });
        assert_eq!(code, 0);
        assert!(text.starts_with("no API keys configured"), "{text}");
        assert!(
            text.contains(
                "team01: fable exhausted since 2026-11-10T14:03:11Z until 2026-11-13T04:00:00Z: Fable limit\n"
            ),
            "{text}"
        );
        assert!(text.contains("team01: five_hour exhausted since"), "{text}");
        assert!(text.contains("team02: exhausted: no\n"), "{text}");
        // This host's profile records were put before the read.
        let levels = bus.puts();
        let names: Vec<_> = levels.iter().map(|s| s.account.as_str()).collect();
        assert_eq!(names, vec!["team01", "team02"]);
        assert!(levels[0].exhausted_buckets.contains_key("fable"));
        assert_eq!(bus.calls()[2], Recorded::Accounts);

        let (_, json, _) = run_on(&cfg, &l, &bus, BudgetCommand::Show { json: true });
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(json["api_keys"], serde_json::json!({}));
        assert_eq!(
            json["profiles"]["team01"]["fable"]["until"],
            "2026-11-13T04:00:00Z"
        );
        assert!(json["profiles"]["team01"]["five_hour"]["at"].is_string());
        assert_eq!(json["profiles"]["team02"], serde_json::json!({}));
    }

    #[test]
    fn budget_clear_on_a_profile_lifts_every_bucket_writes_and_publishes() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        let mut cfg = config_with(&k);
        cfg.claude.profiles = vec!["team01".into()];
        let limits = Limits::at(l.dir.join("limits"));
        for bucket in [limits::FABLE, limits::GENERAL] {
            limits
                .raise(
                    "team01",
                    bucket,
                    profile_flag(NOW, "2026-11-13T04:00:00Z"),
                    ts(NOW),
                )
                .unwrap();
        }
        let mut zeus = subscription("ccc", "zeus");
        zeus.exhausted_buckets.insert(
            limits::FIVE_HOUR.into(),
            profile_flag("2026-11-10T13:00:00Z", "2026-11-10T18:00:00Z"),
        );
        let bus = Arc::new(RecordingBus::new(
            "ccc",
            "atlas",
            Remote::Records(vec![zeus]),
        ));
        let (code, out, _) = run_on(
            &cfg,
            &l,
            &bus,
            BudgetCommand::Clear {
                name: "team01".into(),
            },
        );
        assert_eq!(code, 0);
        assert!(
            out.contains("team01: exhausted flags cleared as of 2026-11-10T14:03:11Z"),
            "{out}"
        );
        assert!(out.ends_with("published to the broker\n"), "{out}");
        let file = limits.try_read("team01", ts(NOW)).unwrap();
        assert!(file.buckets.is_empty());
        assert_eq!(file.cleared_at, Some(ts(NOW)));
        // The last put is the clear's; the levels went before the read.
        let put = bus.puts().pop().unwrap();
        assert_eq!(
            (put.account.as_str(), put.cleared_at),
            ("team01", Some(ts(NOW)))
        );
        // The key's ledger is untouched.
        assert!(l.read("team", &k, ts(NOW)).unwrap().cleared_at.is_none());

        // Every bucket on every host is lifted; a flag raised after the clear
        // is in force again.
        let remote = vec![{
            let mut z = subscription("ccc", "zeus");
            z.exhausted_buckets.insert(
                limits::FIVE_HOUR.into(),
                profile_flag("2026-11-10T13:00:00Z", "2026-11-10T18:00:00Z"),
            );
            z
        }];
        let me = me();
        let flags = |file: &limits::LimitsFile| {
            limits::in_force("team01", file, Some((remote.as_slice(), &me)), ts(NOW))
        };
        assert!(flags(&file).is_empty());
        let later = "2026-11-10T14:30:00Z";
        let file = limits
            .raise(
                "team01",
                limits::FABLE,
                profile_flag(later, "2026-11-13T04:00:00Z"),
                ts(later),
            )
            .unwrap();
        assert_eq!(flags(&file).keys().collect::<Vec<_>>(), vec!["fable"]);
    }

    #[test]
    fn budget_closes_the_bus_when_the_command_fails_after_the_read() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        let cfg = config_with(&k);
        let mut bus = RecordingBus::new("ccc", "atlas", Remote::Records(Vec::new()));
        bus.close_notes = vec!["the broker refused a publish (NotAuthorized)".into()];
        let bus = Arc::new(bus);
        let open_bus = shared(&bus);
        let ctx = BudgetCtx {
            cfg: &cfg,
            ledgers: &l,
            limits: &Limits::at(l.dir.join("limits")),
            now: ts(NOW),
            open_bus: &open_bus,
        };
        // A readable broker, then a figure `set` rejects.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let result = budget_with(
            &ctx,
            &BudgetCommand::Set {
                name: "team".into(),
                reading: spent(-1.0),
            },
            &mut out,
            &mut err,
        );
        assert!(format!("{:#}", result.unwrap_err()).contains("--spent must be"));
        assert_eq!(bus.calls().last(), Some(&Recorded::Close));
        assert!(out.is_empty());
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "note: the broker refused a publish (NotAuthorized)\n"
        );
    }

    /// Opens `bus` as the command's bus, keeping the test's handle to it.
    fn shared(bus: &Arc<RecordingBus>) -> impl Fn() -> Box<dyn Bus> {
        let bus = Arc::clone(bus);
        move || Box::new(Arc::clone(&bus))
    }

    /// Runs `cmd` against `bus`, returning the exit code, stdout and stderr.
    fn run_on(
        cfg: &Config,
        l: &Ledgers,
        bus: &Arc<RecordingBus>,
        cmd: BudgetCommand,
    ) -> (i32, String, String) {
        let open_bus = shared(bus);
        let ctx = BudgetCtx {
            cfg,
            ledgers: l,
            limits: &Limits::at(l.dir.join("limits")),
            now: ts(NOW),
            open_bus: &open_bus,
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = budget_with(&ctx, &cmd, &mut out, &mut err).unwrap();
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn budget_show_puts_this_hosts_level_reads_every_host_and_ignores_its_own_copy() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        let cfg = config_with(&k);
        l.charge("team", &k, ts(NOW), Some(10.0)).unwrap();
        let bus = Arc::new(RecordingBus::new(
            "ccc",
            "atlas",
            Remote::Records(vec![
                spend("ccc", "atlas", "2026-11", 999.0),
                spend("ccc", "zeus", "2026-11", 30.0),
                spend("brenn", "atlas", "2026-10", 5.0),
            ]),
        ));
        let (code, text, _) = run_on(&cfg, &l, &bus, BudgetCommand::Show { json: false });
        assert_eq!(code, 0);
        assert!(
            text.contains("spent $40.00 of $420.00 (this host $10.00)"),
            "{text}"
        );
        assert!(
            text.contains("ignored: brenn/atlas for period 2026-10"),
            "{text}"
        );
        assert!(!text.contains(THIS_HOST_ONLY), "{text}");
        let calls = bus.calls();
        assert_eq!(calls.len(), 3, "{calls:?}");
        match &calls[0] {
            Recorded::PutAccount(level) => {
                assert_eq!((level.host.as_str(), level.usd), ("atlas", 10.0));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(calls[1..], [Recorded::Accounts, Recorded::Close]);

        let (_, json, _) = run_on(&cfg, &l, &bus, BudgetCommand::Show { json: true });
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(json["remote"], true);
        assert_eq!(json["api_keys"]["team"]["spent_usd"], 40.0);
    }

    #[test]
    fn budget_set_is_refused_on_an_unreadable_broker_and_reconciles_against_a_readable_one() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        let cfg = config_with(&k);
        l.charge("team", &k, ts(NOW), Some(10.0)).unwrap();
        let set = || BudgetCommand::Set {
            name: "team".into(),
            reading: spent(100.0),
        };

        let down = Arc::new(RecordingBus::new(
            "ccc",
            "atlas",
            Remote::Unavailable("timed out".into()),
        ));
        let (code, out, err) = run_on(&cfg, &l, &down, set());
        assert_eq!(code, 1);
        assert!(err.contains("the broker could not be read"), "{err}");
        assert!(out.contains("(the broker could not be read)"), "{out}");
        assert_eq!(l.read("team", &k, ts(NOW)).unwrap().adjust_usd, 0.0);
        // Only the level put before the read: the refused `set` puts none.
        let puts: Vec<_> = down.puts().into_iter().map(|s| s.usd).collect();
        assert_eq!(puts, [10.0]);

        let up = Arc::new(RecordingBus::new(
            "ccc",
            "atlas",
            Remote::Records(vec![spend("ccc", "zeus", "2026-11", 30.0)]),
        ));
        let (code, out, _) = run_on(&cfg, &l, &up, set());
        assert_eq!(code, 0);
        assert!(out.contains("correction $60.00"), "{out}");
        assert_eq!(up.puts().pop().map(|s| s.usd), Some(70.0));
    }

    #[test]
    fn budget_set_at_prints_a_note_for_each_host_that_charged_since_the_reading() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        let cfg = config_with(&k);
        let at = "2026-11-10T12:00:00Z";
        let host = |name: &str| Identity {
            publisher: "ccc".into(),
            host: name.into(),
        };
        let other = Ledgers::at(dir.path().join("borg"));
        let charged = other
            .charge("team", &k, ts("2026-11-10T13:00:00Z"), Some(5.0))
            .unwrap();
        let idle = other.read("never", &k, ts(NOW)).unwrap();
        let bus = Arc::new(RecordingBus::new(
            "ccc",
            "atlas",
            Remote::Records(vec![
                to_account_spend("team", &k, &charged, &host("borg")),
                to_account_spend("team", &k, &idle, &host("idle")),
            ]),
        ));
        let (code, out, _) = run_on(
            &cfg,
            &l,
            &bus,
            BudgetCommand::Set {
                name: "team".into(),
                reading: reading(Figure::Spent(20.0), at),
            },
        );
        assert_eq!(code, 0);
        assert_eq!(
            out,
            "note: ccc/borg has charged team since 2026-11-10T12:00:00Z (its record changed at \
             2026-11-10T13:00:00Z); its spend after 2026-11-10T12:00:00Z is not known here and \
             is not counted\n\
             team: 2026-11 spent set to $20.00 as of now ($20.00 at 2026-11-10T12:00:00Z plus \
             $0.00 charged here since) (correction $15.00)\n"
        );
    }

    #[test]
    fn budget_clear_publishes_and_says_whether_the_publish_reached_the_broker() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        let cfg = config_with(&k);
        let clear = || BudgetCommand::Clear {
            name: "team".into(),
        };
        // A flag from another host, ahead of this host's clock.
        let ahead = flagged(spend("ccc", "zeus", "2026-11", 1.0), "2026-11-10T14:05:00Z");
        let bus = Arc::new(RecordingBus::new(
            "ccc",
            "atlas",
            Remote::Records(vec![ahead]),
        ));
        let (code, out, _) = run_on(&cfg, &l, &bus, clear());
        assert_eq!(code, 0);
        assert!(out.contains("is ahead of this host's clock"), "{out}");
        assert!(out.ends_with("published to the broker\n"), "{out}");
        let put = bus.puts().pop();
        assert_eq!(
            put.and_then(|s| s.cleared_at),
            Some(ts("2026-11-10T14:05:01Z"))
        );

        let mut refused = RecordingBus::new("ccc", "atlas", Remote::Records(Vec::new()));
        refused.close_notes = vec!["the broker refused a publish (NotAuthorized)".into()];
        let refused = Arc::new(refused);
        let (_, out, _) = run_on(&cfg, &l, &refused, clear());
        assert!(out.contains("note: the broker refused a publish"), "{out}");
        assert!(out.contains("cleared on this host only"), "{out}");
    }

    #[test]
    fn budget_show_json_on_an_unreadable_broker_keeps_stdout_json_and_notes_on_stderr() {
        let dir = crate::testutil::TempDir::new("budget");
        let l = Ledgers::at(dir.path().to_path_buf());
        let k = key("UTC");
        let cfg = config_with(&k);
        l.charge("team", &k, ts(NOW), Some(10.0)).unwrap();
        let mut down = RecordingBus::new("ccc", "atlas", Remote::Unavailable("timed out".into()));
        down.close_notes = vec!["account spend not read from the broker: timed out".into()];
        let down = Arc::new(down);
        let (code, out, err) = run_on(&cfg, &l, &down, BudgetCommand::Show { json: true });
        assert_eq!(code, 0);
        let json: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(json["remote"], false);
        assert_eq!(json["broker_error"], "timed out");
        assert_eq!(json["api_keys"]["team"]["spent_usd"], 10.0);
        assert_eq!(json["api_keys"]["team"]["broker_unreadable"], true);
        assert_eq!(
            err,
            "note: account spend not read from the broker: timed out\n"
        );
    }

    #[test]
    fn another_hosts_spend_and_flag_reach_the_views_selection_reads() {
        let dir = crate::testutil::TempDir::new("budget");
        let env: BTreeMap<String, String> = [(
            "XDG_STATE_HOME".to_string(),
            dir.path().display().to_string(),
        )]
        .into_iter()
        .collect();
        let k = key("UTC");
        let cfg = config_with(&k);
        let l = Ledgers::in_env(&env);
        l.charge("team", &k, ts(NOW), Some(10.0)).unwrap();

        let over = RecordingBus::new(
            "ccc",
            "atlas",
            Remote::Records(vec![spend("ccc", "zeus", "2026-11", 395.0)]),
        );
        let views = bus_accounts(&cfg, &env, ts(NOW), &over).keys;
        let v = &views["team"];
        assert_eq!((v.spent_usd, v.local_usd, v.remote), (405.0, 10.0, true));
        assert!(!v.in_budget(), "{v:?}");
        // The read publishes nothing.
        assert_eq!(over.calls(), [Recorded::Accounts]);

        let flag = RecordingBus::new(
            "ccc",
            "atlas",
            Remote::Records(vec![flagged(
                spend("ccc", "zeus", "2026-11", 1.0),
                "2026-11-10T14:00:00Z",
            )]),
        );
        let v = &bus_accounts(&cfg, &env, ts(NOW), &flag).keys["team"];
        assert!(v.exhausted.is_some() && !v.in_budget(), "{v:?}");

        let down = RecordingBus::new("ccc", "atlas", Remote::Unavailable("down".into()));
        let v = &bus_accounts(&cfg, &env, ts(NOW), &down).keys["team"];
        assert_eq!(
            (v.spent_usd, v.remote, v.broker_unreadable),
            (10.0, false, true)
        );
        assert!(v.under_line() && !v.on_pace(), "{v:?}");
    }

    #[test]
    fn one_account_read_serves_the_keys_and_the_profiles_flags() {
        let dir = crate::testutil::TempDir::new("budget");
        let env: BTreeMap<String, String> = [(
            "XDG_STATE_HOME".to_string(),
            dir.path().display().to_string(),
        )]
        .into_iter()
        .collect();
        let k = key("UTC");
        let mut cfg = config_with(&k);
        cfg.claude.profiles = vec!["team01".into(), "team02".into()];
        Limits::in_env(&env)
            .raise(
                "team01",
                limits::FABLE,
                profile_flag(NOW, "2026-11-13T04:00:00Z"),
                ts(NOW),
            )
            .unwrap();

        // Another host's flag counts; this host's own retained record does
        // not, nor does an expired flag.
        let mut zeus = subscription("ccc", "zeus");
        zeus.exhausted_buckets.insert(
            limits::FIVE_HOUR.into(),
            profile_flag(NOW, "2026-11-10T18:00:00Z"),
        );
        zeus.exhausted_buckets.insert(
            limits::GENERAL.into(),
            profile_flag("2026-11-09T14:00:00Z", "2026-11-10T00:00:00Z"),
        );
        let mut own = subscription("ccc", "atlas");
        own.account = "team02".into();
        own.exhausted_buckets.insert(
            limits::GENERAL.into(),
            profile_flag(NOW, "2026-11-13T04:00:00Z"),
        );
        let bus = RecordingBus::new(
            "ccc",
            "atlas",
            Remote::Records(vec![zeus, own, spend("ccc", "zeus", "2026-11", 5.0)]),
        );
        let read = bus_accounts(&cfg, &env, ts(NOW), &bus);
        assert_eq!(read.keys["team"].spent_usd, 5.0);
        assert_eq!(
            read.flags["team01"].keys().collect::<Vec<_>>(),
            vec!["fable", "five_hour"]
        );
        assert!(read.flags["team02"].is_empty(), "{read:?}");
        assert_eq!(bus.calls(), [Recorded::Accounts]);

        // With the broker not read the flags are this host's alone.
        let read = bus_accounts(&cfg, &env, ts(NOW), &crate::bus::NoBus);
        assert_eq!(
            read.flags["team01"].keys().collect::<Vec<_>>(),
            vec!["fable"]
        );
        assert!(!read.keys["team"].remote);

        // A clear lifts every bucket at the next read.
        Limits::in_env(&env).clear("team01", ts(NOW), &[]).unwrap();
        let read = bus_accounts(&cfg, &env, ts(NOW), &crate::bus::NoBus);
        assert!(read.flags["team01"].is_empty(), "{read:?}");

        // With neither a key nor a profile nothing is read.
        let none = RecordingBus::new("ccc", "atlas", Remote::Records(Vec::new()));
        assert_eq!(
            bus_accounts(&Config::default(), &env, ts(NOW), &none),
            Accounts::default()
        );
        assert!(none.calls().is_empty());
    }

    #[test]
    fn a_remote_read_is_read_as_the_given_identity() {
        let me = me();
        assert!(matches!(remote_of(&Remote::Off, &me), RemoteRead::Off));
        let records = Remote::Records(vec![spend("ccc", "zeus", "2026-11", 1.0)]);
        match remote_of(&records, &me) {
            RemoteRead::Records(r, who) => assert_eq!((r.len(), who), (1, &me)),
            _ => panic!("records are read as the identity"),
        }
        assert!(matches!(
            remote_of(&Remote::Unavailable("down".into()), &me),
            RemoteRead::Unavailable
        ));
    }

    #[test]
    fn publish_levels_puts_every_key_and_profile_and_nothing_without_an_identity() {
        let dir = crate::testutil::TempDir::new("budget");
        let env: BTreeMap<String, String> = [(
            "XDG_STATE_HOME".to_string(),
            dir.path().display().to_string(),
        )]
        .into_iter()
        .collect();
        let k = key("UTC");
        let mut cfg = config_with(&k);
        cfg.claude.api_keys.insert("lab".into(), k.clone());
        cfg.claude.profiles = vec!["team01".into(), "team02".into()];
        Ledgers::in_env(&env)
            .charge("team", &k, ts(NOW), Some(10.0))
            .unwrap();

        let bus = RecordingBus::new("ccc", "atlas", Remote::Records(Vec::new()));
        publish_levels(&cfg, &env, ts(NOW), &bus);
        let puts: Vec<_> = bus
            .puts()
            .into_iter()
            .map(|s| (s.account, s.host, s.usd))
            .collect();
        assert_eq!(
            puts,
            [
                ("lab".to_string(), "atlas".to_string(), 0.0),
                ("team".to_string(), "atlas".to_string(), 10.0),
                ("team01".to_string(), "atlas".to_string(), 0.0),
                ("team02".to_string(), "atlas".to_string(), 0.0),
            ]
        );
        // Publishing reads nothing.
        assert_eq!(bus.calls().len(), 4);

        let reading = RecordingBus::reading(Remote::Records(Vec::new()));
        publish_levels(&cfg, &env, ts(NOW), &reading);
        assert!(reading.calls().is_empty());
    }

    #[test]
    fn a_bus_that_does_not_publish_still_counts_other_hosts_and_skips_its_own() {
        let dir = crate::testutil::TempDir::new("budget");
        let env: BTreeMap<String, String> = [(
            "XDG_STATE_HOME".to_string(),
            dir.path().display().to_string(),
        )]
        .into_iter()
        .collect();
        let k = key("UTC");
        let cfg = config_with(&k);
        let l = Ledgers::in_env(&env);
        l.charge("team", &k, ts(NOW), Some(10.0)).unwrap();
        let records = Remote::Records(vec![
            // This host's record from a time its bus was on: its ledger
            // counts instead.
            spend("ccc", "atlas", "2026-11", 999.0),
            spend("ccc", "zeus", "2026-11", 30.0),
        ]);

        let bus = RecordingBus::reading(records.clone());
        let v = &bus_accounts(&cfg, &env, ts(NOW), &bus).keys["team"];
        assert_eq!((v.spent_usd, v.local_usd, v.remote), (40.0, 10.0, true));

        let bus = Arc::new(RecordingBus::reading(records));
        let (code, text, _) = run_on(&cfg, &l, &bus, BudgetCommand::Show { json: false });
        assert_eq!(code, 0);
        assert!(
            text.contains("spent $40.00 of $420.00 (this host $10.00)"),
            "{text}"
        );
        assert!(!text.contains(THIS_HOST_ONLY), "{text}");
        assert_eq!(bus.calls(), [Recorded::Accounts, Recorded::Close]);

        // A broker it cannot read leaves it on this host's files, and `set`
        // goes ahead.
        let off = Arc::new(RecordingBus::reading(Remote::Off));
        let (code, text, _) = run_on(&cfg, &l, &off, BudgetCommand::Show { json: false });
        assert_eq!(code, 0);
        assert!(text.contains(THIS_HOST_ONLY), "{text}");
        let (code, out, _) = run_on(
            &cfg,
            &l,
            &off,
            BudgetCommand::Set {
                name: "team".into(),
                reading: spent(100.0),
            },
        );
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("spent set to $100.00"), "{out}");
        assert!(off.puts().is_empty());
    }
}

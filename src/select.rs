//! Claude account selection: score every configured profile from its retained
//! usage snapshot and pick the one with the most headroom per hour.
//!
//! Fable work draws on both weekly buckets at once, so a Fable model is scored
//! by whichever bucket runs out first, and non-Fable work is scored against the
//! general remainder net of what the Fable remainder will need.
//!
//! A missing 5-hour window is an unspent one: every account has that window.
//! A missing weekly window is a bucket the account does not have, and a model
//! that spends that bucket cannot use the account.
//!
//! The interactive reserve holds `interactive_reserve_pct` points of general
//! quota on the listed profiles with the farthest real general reset, for
//! sessions at the terminal: a profile whose whole general remainder is held
//! scores zero for every model.
//!
//! Accounts are taken by stage, in `[claude.selection] stage_order`: `quota`
//! (a profile scoring above zero with both reserves in force), `api-key` (an
//! API key that may be spent) and `fable-reserve` (a profile scoring above
//! zero once the Fable reserve is ignored), then always `interactive-reserve`
//! (a profile scoring above zero once both reserves are ignored). When no
//! stage supplies one, the best usable profile, else preference order, takes
//! the turn.
//!
//! Within the `quota` and `fable-reserve` stages candidates rank by tier before
//! score: an account above its 5-hour knee with a positive score (tier 1)
//! beats any account in its 5-hour ramp or scoring zero (tier 2), whatever the
//! weekly rates say, and ties go to `profiles` order.

use std::collections::BTreeMap;

use anyhow::{bail, Result};
use claude_usage_mqtt_core::{AuthState, FIVE_HOUR};
use jiff::{SignedDuration, Timestamp};

use crate::audit_view::sanitize;
use crate::budget::{Accounts, BudgetView, ProfileFlags};
use crate::config::{ApiKeyConfig, ClaudeConfig, EnvSource, SelectionConfig, Stage};
use crate::glob::any_match;
use crate::harness::claude::Account;
use crate::harness::diag;
use crate::limits;
use crate::tuning::{
    reset_suffix, weight_note, AccountPriority, NotApplied, ResetApplied, Tuning, WEEK_HOURS,
};
use crate::usage::{ProfileUsage, UsageReport, UsageSource};

/// One weekly bucket the account actually has.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bucket {
    /// Percent of the tightest matching window spent, capped at
    /// [`READING_CEILING_PCT`].
    pub util: f64,
    /// Hours until `resets_at`, floored by `min_time_left_h`.
    pub hours: f64,
    /// The reset `hours` counts to: the window's reset, or its fallback, after
    /// any weekly-reset override and before the floor.
    pub resets_at: Timestamp,
}

/// One profile's scoring inputs and its computed score.
#[derive(Debug, Clone, PartialEq)]
pub struct Scored {
    pub profile: String,
    /// Percent of the 5-hour window spent, capped at [`READING_CEILING_PCT`].
    pub util5: f64,
    /// `None`: no window matched `general_windows`; the account has no general
    /// weekly bucket, either because it is not entitled to one or because the
    /// daemon could not read its utilisation.
    pub general: Option<Bucket>,
    /// `None`: no window matched `fable_windows`; the account is not entitled
    /// to Fable, or the daemon could not read that bucket's utilisation.
    pub fable: Option<Bucket>,
    /// This profile's 5-hour floor and knee in remaining percent, after its
    /// per-profile overrides.
    pub five_hour_floor_pct: f64,
    pub five_hour_knee_pct: f64,
    /// The weight this profile's score is multiplied by for the model; 1 when
    /// no knob sets one.
    pub weight: f64,
    pub gate5: f64,
    pub score: f64,
    /// The hold that zeroed this profile's weekly term: the one whose
    /// release would help first.
    pub held: Option<Hold>,
    pub usable: bool,
    /// Why this profile is unusable; always `None` for a candidate.
    pub reason: Option<String>,
    /// `reason` as a type: set exactly when `reason` is.
    pub out: Option<Out>,
    /// Things worth knowing about a profile that is a candidate: its weight
    /// and weekly-reset override, then the scoring pass it came from, then why
    /// it is in tier 2. Always empty for an unusable profile.
    pub notes: Vec<String>,
}

impl Scored {
    /// 1: above the 5-hour knee with a positive score; 2: any other usable
    /// profile. `None` for an unusable profile.
    pub fn tier(&self) -> Option<u8> {
        self.usable.then(|| self.candidate_tier())
    }

    /// The tier this profile would have as a candidate, usable or not.
    fn candidate_tier(&self) -> u8 {
        if self.gate5 >= 1.0 && self.score > 0.0 {
            1
        } else {
            2
        }
    }

    /// Why this candidate is in tier 2, or `None` for a tier-1 one.
    fn tier_two_reason(&self) -> Option<&'static str> {
        match self.candidate_tier() {
            1 => None,
            _ if self.gate5 < 1.0 => Some("in the 5-hour ramp"),
            _ => Some(self.zero_reason()),
        }
    }

    /// Why this profile's weekly score is zero, as a phrase.
    fn zero_reason(&self) -> &'static str {
        match self.held {
            Some(Hold::Interactive) => HELD_FOR_INTERACTIVE,
            Some(Hold::Fable) => HELD_FOR_FABLE,
            None => "weekly score is zero",
        }
    }

    /// The notes as one line, or `None` when there are none.
    pub fn note(&self) -> Option<String> {
        (!self.notes.is_empty()).then(|| self.notes.join("; "))
    }
}

/// Why a profile the Fable reserve zeroed scores zero.
const HELD_FOR_FABLE: &str = "general quota is held for Fable";

/// Why a profile the interactive reserve zeroed scores zero.
const HELD_FOR_INTERACTIVE: &str = "general quota is held for interactive sessions";

/// A hold that can zero a profile's weekly term.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    /// General quota held back for the Fable bucket's remainder.
    Fable,
    /// General quota held back for interactive sessions.
    Interactive,
}

/// Which holds a scoring pass applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Holds {
    /// Hold general quota back for the Fable bucket's remainder.
    pub fable: bool,
    /// Hold each profile's share of the interactive reserve.
    pub interactive: bool,
}

/// One profile's share of the interactive reserve for one selection.
#[derive(Debug, Clone, PartialEq)]
pub struct ReserveHold {
    pub profile: String,
    /// Percentage points of the profile's general weekly bucket held.
    pub held_pct: f64,
    /// The general bucket's reset as published, before any weekly-reset
    /// override; `None` for a window published without one.
    pub real_reset: Option<Timestamp>,
}

/// The interactive reserve for one selection: each listed profile that is in
/// `candidates` and has a fresh, readable general bucket with no `general`
/// flag in force, farthest real reset first (a window without one
/// as `now + 168 h`; ties in list order), holds what it has left of what the
/// earlier ones lacked, until `interactive_reserve_pct` points are held. Empty
/// without a report.
pub fn interactive_holds(
    sel: &SelectionConfig,
    report: Option<&UsageReport>,
    flags: &BTreeMap<String, ProfileFlags>,
    candidates: &[String],
    now: Timestamp,
) -> Vec<ReserveHold> {
    let Some(report) = report else {
        return Vec::new();
    };
    let mut eligible: Vec<(&String, f64, Timestamp, Option<Timestamp>)> = sel
        .interactive_reserve_profiles
        .iter()
        .filter(|p| candidates.contains(p))
        .filter(|p| {
            flags
                .get(*p)
                .is_none_or(|f| f.get(limits::GENERAL).is_none())
        })
        .filter_map(|p| {
            let usage = report.profile(p)?;
            readable(sel, usage, now).ok()?;
            let (w, order) = general_window(sel, usage, now)?;
            Some((p, spent_pct(w), order, w.resets_at))
        })
        .collect();
    // A stable sort keeps list order among equal resets.
    eligible.sort_by_key(|e| std::cmp::Reverse(e.2));
    let mut need = sel.interactive_reserve_pct;
    let mut holds = Vec::new();
    for (profile, util, _, real_reset) in eligible {
        if need <= 0.0 {
            break;
        }
        let held_pct = (100.0 - util).min(need);
        need -= held_pct;
        holds.push(ReserveHold {
            profile: profile.clone(),
            held_pct,
            real_reset,
        });
    }
    holds
}

/// Why a scored profile is unusable, as a type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Out {
    /// The login is not `Ok`.
    Auth,
    /// The daemon carried the reading forward.
    CarriedForward,
    /// The reading is older than `stale_grace_s`.
    Stale,
    /// No snapshot is published for the profile.
    NoSnapshot,
    /// The broker could not be read, or the daemon reports itself offline.
    NoData,
    /// The 5-hour window is at or below its floor.
    FiveHourFloor,
    /// No window matched `general_windows`.
    NoGeneralWindow,
    /// No window matched `fable_windows`, for a Fable model.
    NoFableWindow,
    /// The 5-hour bucket is flagged exhausted.
    FiveHourExhausted,
    /// A weekly bucket the model draws on is flagged exhausted.
    WeeklyExhausted,
}

impl Out {
    /// Whether this reason is an exhausted flag rather than a reading.
    pub fn is_flag(self) -> bool {
        matches!(self, Out::FiveHourExhausted | Out::WeeklyExhausted)
    }
}

/// Whether `s` is unusable because of an exhausted flag.
fn is_flagged(s: &Scored) -> bool {
    s.out.is_some_and(Out::is_flag)
}

/// The flag in force that makes a profile unusable for a model, as an
/// unusable reason: a `five_hour` or `general` flag for every model, a
/// `fable` flag for a Fable model only. `None` when no such flag is in force.
fn flag_out(flags: Option<&ProfileFlags>, fable: bool) -> Option<(Out, String)> {
    let flags = flags?;
    [
        (limits::FIVE_HOUR, Out::FiveHourExhausted),
        (limits::GENERAL, Out::WeeklyExhausted),
        (limits::FABLE, Out::WeeklyExhausted),
    ]
    .into_iter()
    .filter(|(bucket, _)| fable || *bucket != limits::FABLE)
    .find_map(|(bucket, out)| {
        let flag = flags.get(bucket)?;
        let reason = match flag.until {
            Some(until) => format!("{bucket} exhausted until {until} (flagged {})", flag.at),
            None => format!("{bucket} exhausted (flagged {})", flag.at),
        };
        Some((out, reason))
    })
}

impl Choice {
    /// Writes everything the operator needs to understand this choice to
    /// stderr: the dropped profiles, any fallback to preference order, a
    /// tier-2 winner and a winner spending the Fable reserve.
    pub fn report(&self) {
        for warning in &self.warnings {
            diag(warning);
        }
        if let Some(reason) = &self.degraded {
            diag(format_args!("falling back to configured order: {reason}"));
        }
        if let Some(note) = self.tier_note() {
            diag(note);
        }
        if let Some(note) = self.stage_note() {
            diag(format_args!("note: {note}"));
        }
        for note in &self.key_notes {
            diag(format_args!("note: {note}"));
        }
    }

    /// Says why the chosen account came from tier 2; `None` when it came from
    /// tier 1 or the choice fell back to preference order.
    pub fn tier_note(&self) -> Option<String> {
        let winner = self
            .scored
            .iter()
            .find(|s| s.usable && s.profile == self.account.profile)?;
        let reason = winner.tier_two_reason()?;
        Some(format!("{} chosen from tier 2: {reason}", winner.profile))
    }

    /// Says that the chosen profile spends a reserve; `None` unless the
    /// `fable-reserve` or `interactive-reserve` stage supplied it.
    pub fn stage_note(&self) -> Option<String> {
        let reserve = match self.stage? {
            Stage::FableReserve => "the Fable reserve",
            Stage::InteractiveReserve => "the interactive reserve",
            Stage::ApiKeyPaced | Stage::Quota | Stage::ApiKey => return None,
        };
        Some(format!(
            "no profile has general quota beyond {reserve}; {} spends into it",
            self.account.profile
        ))
    }
}

/// The numbers a score is computed from.
struct Features {
    util5: f64,
    /// The profile's resolved 5-hour floor and knee, remaining percent.
    floor: f64,
    knee: f64,
    gate5: f64,
    /// `None`: no window matched `general_windows`; the account has no general
    /// weekly bucket.
    general: Option<Bucket>,
    /// `None`: no window matched `fable_windows`; the account is not entitled
    /// to Fable.
    fable: Option<Bucket>,
    /// The account's priority knobs for the model being scored.
    priority: AccountPriority,
    /// The weekly-reset override against each bucket; `None` without an
    /// override or without the bucket.
    moved_g: Option<ResetApplied>,
    moved_f: Option<ResetApplied>,
}

/// Whether a selection may overflow to an API key.
#[derive(Clone, Copy)]
pub struct Keys {
    /// False for a turn at the terminal: no key is considered.
    pub eligible: bool,
}

/// What selection made of the API keys.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyDecision {
    /// No key is configured, or keys are not eligible for this turn.
    Ineligible,
    /// The `api-key-paced` stage took a key; the `api-key` stage was not
    /// reached.
    Paced,
    /// A profile won before the `api-key` stage was reached.
    ProfileWon,
    /// Usage data is unavailable, so preference order picks a profile.
    UsageUnknown,
    /// The keys were looked at: the one taken, or why each was passed over.
    Looked {
        took: Option<String>,
        passed: Vec<(String, String)>,
    },
}

/// What the `api-key-paced` stage made of the API keys.
#[derive(Debug, Clone, PartialEq)]
pub enum PacedDecision {
    /// Keys are not eligible for this turn, or no key's `ahead_models` match
    /// the model.
    NotApplicable,
    /// The keys were looked at: the one taken, or why each was passed over.
    Looked {
        took: Option<String>,
        passed: Vec<(String, String)>,
    },
}

/// The selected account, with the table behind the decision.
#[derive(Debug, Clone)]
pub struct Choice {
    pub account: Account,
    pub scored: Vec<Scored>,
    /// Set when the choice fell back to preference order instead of a score.
    pub degraded: Option<String>,
    /// Profiles dropped before scoring, and why.
    pub warnings: Vec<String>,
    pub keys: KeyDecision,
    /// What the `api-key-paced` stage made of the keys.
    pub paced: PacedDecision,
    /// What the key rule has to say about this choice, one line each.
    pub key_notes: Vec<String>,
    /// The stage that supplied the account; `None` for the last resort and
    /// for a degraded choice.
    pub stage: Option<Stage>,
    /// The interactive reserve of this selection, in fill order; `None` when
    /// `interactive_reserve_profiles` is empty.
    pub holds: Option<Vec<ReserveHold>>,
}

/// Pick the account for a Claude run: drop profiles with no local credential,
/// score the rest against the retained usage and their exhausted flags, and
/// walk the stages: an API key under its pace line whose `ahead_models` match
/// the model, then the best profile scoring above zero with the Fable reserve
/// and the interactive reserve in force, then the `api-key` and
/// `fable-reserve` stages in `[claude.selection] stage_order` (the latter
/// keeping the interactive reserve), then `interactive-reserve`, which
/// releases both. When no stage supplies an account, the
/// best usable profile takes the run, else, when usage data is unavailable
/// and some candidate has no flag in force for the model, preference order
/// does.
///
/// Profiles and keys named in `exclude` are not considered at all.
///
/// `accounts` is the account read: called at most once, always when there is
/// a candidate profile, and otherwise only when a key passes the gates that
/// need no budget. Its flags are already resolved at the read's clock; `now`
/// is not applied to them.
///
/// The only error is having nothing to run as: no credentialed profile left
/// and no key taken. Not called with empty `profiles`: that is the ambient
/// login, which has no account to choose.
#[allow(clippy::too_many_arguments)]
pub fn choose(
    claude: &ClaudeConfig,
    tuning: &Tuning,
    env: &dyn EnvSource,
    model: &str,
    now: Timestamp,
    usage: &UsageSource,
    exclude: &[String],
    keys: Keys,
    accounts: &dyn Fn() -> Accounts,
) -> Result<Choice> {
    let mut candidates: Vec<Account> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut looked_for: Vec<String> = Vec::new();
    let excluded: Vec<&String> = claude
        .profiles
        .iter()
        .filter(|p| exclude.contains(p))
        .collect();
    for profile in claude.profiles.iter().filter(|p| !exclude.contains(p)) {
        let account = Account::from_config(claude, profile, env);
        match account.require_credential() {
            Ok(()) => candidates.push(account),
            Err(missing) => {
                warnings.push(format!("{missing}; not a candidate"));
                looked_for.push(account.credential_path().display().to_string());
            }
        }
    }

    let names: Vec<String> = candidates.iter().map(|a| a.profile.clone()).collect();
    let read = std::cell::OnceCell::new();
    let no_flags = BTreeMap::new();
    let flags = if names.is_empty() {
        &no_flags
    } else {
        &read.get_or_init(accounts).flags
    };
    let fable = any_match(&claude.selection.fable_models, model);
    let (report, mut degraded) = match usage {
        UsageSource::Unavailable(reason) => {
            (None, Some(format!("usage data unavailable: {reason}")))
        }
        UsageSource::Report(r) if !r.daemon_online() => (
            None,
            Some("the usage daemon reports itself offline".to_string()),
        ),
        UsageSource::Report(r) => (Some(r), None),
    };

    let sel = &claude.selection;
    let holds = interactive_holds(sel, report, flags, &names, now);
    let reported_holds = || (!sel.interactive_reserve_profiles.is_empty()).then(|| holds.clone());
    let unscored_reason = degraded.clone().unwrap_or_default();
    let score = |pass: Holds| -> Vec<Scored> {
        if names.is_empty() {
            return Vec::new();
        }
        match report {
            Some(r) => score_flagged(sel, tuning, &names, r, model, now, flags, pass, &holds),
            None => {
                let reason = &unscored_reason;
                names
                    .iter()
                    .map(|p| {
                        let (out, reason) =
                            flag_out(flags.get(p), fable).unwrap_or((Out::NoData, reason.clone()));
                        unscored(tuning, p, model, out, reason)
                    })
                    .collect()
            }
        }
    };
    let winner = |profile: &str| {
        candidates
            .iter()
            .find(|a| a.profile == profile)
            .cloned()
            .expect("the scored profiles are the candidate profiles")
    };
    let keys_ineligible = !keys.eligible || claude.api_keys.is_empty();

    // `quota`: a profile scoring above zero with both reserves in force.
    let mut scored = score(Holds {
        fable: sel.reserve_general_for_fable,
        interactive: true,
    });

    // `api-key-paced`, always first: it reads no usage data and needs no
    // candidate profile.
    let mut paced = PacedDecision::NotApplicable;
    let applicable = claude
        .api_keys
        .keys()
        .any(|name| any_match(tuning.ahead_models(name), model));
    if !keys_ineligible && applicable {
        let views = || read.get_or_init(accounts).keys.clone();
        let (took, passed) = pick_paced_key(claude, tuning, env, model, exclude, &views);
        paced = PacedDecision::Looked {
            took: took.as_ref().map(|(name, _)| name.clone()),
            passed,
        };
        if let Some((name, view)) = took {
            let note = format!(
                "API key {name} takes {model} ahead of quota: ${:.2} of ${:.2} pace line (${:.2} budget, line ends {}){}",
                view.spent_usd,
                view.pace_usd,
                view.budget_usd,
                view.pace_end,
                view.this_host_suffix(),
            );
            let account =
                Account::for_key(claude, &name, env).expect("a taken key is a configured key");
            return Ok(Choice {
                account,
                scored,
                degraded: None,
                warnings,
                keys: KeyDecision::Paced,
                paced,
                key_notes: vec![note],
                stage: Some(Stage::ApiKeyPaced),
                holds: reported_holds(),
            });
        }
    }

    let mut won = positive_best(&scored).map(|p| (p, Stage::Quota));
    let mut decision = None;
    let mut key_notes = Vec::new();

    // Config validation puts `quota` first and each stage once.
    for &stage in &sel.stage_order[1..] {
        if won.is_some() {
            break;
        }
        match stage {
            Stage::Quota => unreachable!("quota is taken before the walk"),
            Stage::ApiKeyPaced => {
                unreachable!("config validation keeps api-key-paced out of stage_order")
            }
            Stage::InteractiveReserve => {
                unreachable!("config validation keeps interactive-reserve out of stage_order")
            }
            Stage::ApiKey => {
                let d = if keys_ineligible {
                    KeyDecision::Ineligible
                } else if degraded.is_some() && scored.iter().any(|s| !is_flagged(s)) {
                    // Nothing is known of the unflagged candidates: one of them is tried.
                    KeyDecision::UsageUnknown
                } else {
                    // No profile can take the work: the key does.
                    let cannot: Vec<String> = excluded
                        .iter()
                        .map(|p| format!("{p}: set aside"))
                        .chain(
                            scored
                                .iter()
                                .map(|s| format!("{}: {}", s.profile, profile_state(s))),
                        )
                        .collect();
                    let views = || read.get_or_init(accounts).keys.clone();
                    let (took, passed) = pick_key(claude, tuning, env, model, exclude, &views);
                    if let Some((name, view)) = &took {
                        key_notes.push(format!(
                            "no profile can take {model} ({}); using API key {name}: ${:.2} of ${:.2} spent this month{}",
                            cannot.join("; "),
                            view.spent_usd,
                            view.budget_usd,
                            view.this_host_suffix(),
                        ));
                    } else {
                        key_notes.extend(
                            passed
                                .iter()
                                .map(|(name, why)| format!("API key {name} passed over: {why}")),
                        );
                    }
                    KeyDecision::Looked {
                        took: took.map(|(name, _)| name),
                        passed,
                    }
                };
                if let KeyDecision::Looked {
                    took: Some(name), ..
                } = &d
                {
                    let account = Account::for_key(claude, name, env)
                        .expect("a taken key is a configured key");
                    return Ok(Choice {
                        account,
                        scored,
                        degraded: None,
                        warnings,
                        keys: d,
                        paced,
                        key_notes,
                        stage: Some(Stage::ApiKey),
                        holds: reported_holds(),
                    });
                }
                decision = Some(d);
            }
            Stage::FableReserve => {
                // The reserve held back quota the scores did not show: only
                // with scored usage, a non-Fable model, the reserve on and
                // something usable that it zeroed.
                let applies = report.is_some()
                    && !fable
                    && sel.reserve_general_for_fable
                    && scored.iter().any(|s| s.usable);
                if applies {
                    scored = score(Holds {
                        fable: false,
                        interactive: true,
                    });
                    won = positive_best(&scored).map(|p| (p, Stage::FableReserve));
                }
            }
        }
    }
    // `interactive-reserve`, always last: the interactive reserve held back
    // quota the scores did not show, and nothing else supplied an account.
    let applies = won.is_none()
        && report.is_some()
        && holds.iter().any(|h| h.held_pct > 0.0)
        && scored.iter().any(|s| s.usable);
    if applies {
        scored = score(Holds {
            fable: false,
            interactive: false,
        });
        won = positive_best(&scored).map(|p| (p, Stage::InteractiveReserve));
    }
    // The `api-key` stage was not reached: a profile won first.
    let decision = decision.unwrap_or(if keys_ineligible {
        KeyDecision::Ineligible
    } else {
        KeyDecision::ProfileWon
    });

    if candidates.is_empty() {
        let suffix = if key_notes.is_empty() {
            String::new()
        } else {
            format!("; {}", key_notes.join("; "))
        };
        if looked_for.is_empty() {
            bail!(
                "no configured Claude profile is left once {} is set aside{suffix}",
                exclude.join(", ")
            );
        }
        bail!(
            "no configured Claude profile has a local credential; looked for {}{suffix}",
            looked_for.join(", ")
        );
    }

    let (account, stage) = match (won, best_of(&scored)) {
        (Some((profile, stage)), _) => (winner(&profile), Some(stage)),
        (None, Some(profile)) => (winner(&profile), None),
        (None, None) => {
            if degraded.is_none() {
                degraded = Some(format!(
                    "no candidate is usable ({})",
                    scored
                        .iter()
                        .map(|s| format!(
                            "{}: {}",
                            s.profile,
                            s.reason.as_deref().unwrap_or("unknown")
                        ))
                        .collect::<Vec<_>>()
                        .join("; ")
                ));
            }
            // The first candidate with no flag in force for the model, else
            // the first.
            let account = scored
                .iter()
                .find(|s| !is_flagged(s))
                .map_or_else(|| candidates[0].clone(), |s| winner(&s.profile));
            (account, None)
        }
    };

    Ok(Choice {
        account,
        scored,
        degraded,
        warnings,
        keys: decision,
        paced,
        key_notes,
        stage,
        holds: reported_holds(),
    })
}

/// The profile [`best_of`] names, when it scores above zero.
fn positive_best(scored: &[Scored]) -> Option<String> {
    let best = best_of(scored)?;
    scored
        .iter()
        .any(|s| s.profile == best && s.score > 0.0)
        .then_some(best)
}

/// A scored profile's state in one phrase: its unusable reason, or why a
/// usable one scores zero.
fn profile_state(s: &Scored) -> String {
    match &s.reason {
        Some(reason) => reason.clone(),
        None => s.zero_reason().to_string(),
    }
}

/// Each key passed over, by name, with why.
type Passed = Vec<(String, String)>;

/// The first key that is not excluded, has a key file, matches `model` and
/// is in budget, trying keys by descending weight for `model` and then in name
/// order; and why every other key was passed over. The pace line does not
/// apply here, whatever the key's `ahead_models`: work that no profile can
/// take is the signal to spend the key, so an in-budget key is taken for any
/// model its `models` match. To keep a key off some work, narrow its
/// `models`; to keep it off all work, remove its `[claude.api_keys.<name>]`
/// table. `budget` is called once, and not at all when no key passes the
/// gates that need no budget.
fn pick_key(
    claude: &ClaudeConfig,
    tuning: &Tuning,
    env: &dyn EnvSource,
    model: &str,
    exclude: &[String],
    budget: &dyn Fn() -> BTreeMap<String, BudgetView>,
) -> (Option<(String, BudgetView)>, Passed) {
    let (open, passed) = open_keys(claude, tuning, env, model, exclude, |_| None);
    take_first(open, passed, budget, |view| {
        if view.in_budget() {
            Ok(())
        } else {
            Err(budget_reason(view))
        }
    })
}

/// The `api-key-paced` stage's pick: the first key that passes
/// [`pick_key`]'s gates, has `ahead_models` matching `model` and is
/// [on pace](BudgetView::on_pace), in [`pick_key`]'s order; and why every
/// other key was passed over. `budget` is called as [`pick_key`] calls it.
fn pick_paced_key(
    claude: &ClaudeConfig,
    tuning: &Tuning,
    env: &dyn EnvSource,
    model: &str,
    exclude: &[String],
    budget: &dyn Fn() -> BTreeMap<String, BudgetView>,
) -> (Option<(String, BudgetView)>, Passed) {
    let (open, passed) = open_keys(claude, tuning, env, model, exclude, |name| {
        (!any_match(tuning.ahead_models(name), model))
            .then(|| "ahead_models do not match".to_string())
    });
    take_first(open, passed, budget, |view| {
        if !view.in_budget() {
            Err(budget_reason(view))
        } else if !view.on_pace() {
            Err(view.pace_reason())
        } else {
            Ok(())
        }
    })
}

/// The keys that pass [`key_gate`] and then `gate`, by descending weight for
/// `model` and then by name; and why every other key was passed over.
fn open_keys(
    claude: &ClaudeConfig,
    tuning: &Tuning,
    env: &dyn EnvSource,
    model: &str,
    exclude: &[String],
    gate: impl Fn(&str) -> Option<String>,
) -> (Vec<String>, Passed) {
    let mut passed = Vec::new();
    let mut open = Vec::new();
    for (name, key) in &claude.api_keys {
        let why = key_gate(claude, env, model, exclude, name, key).or_else(|| gate(name));
        match why {
            Some(why) => passed.push((name.clone(), why)),
            None => open.push(name.clone()),
        }
    }
    // A stable sort keeps name order among equal weights.
    open.sort_by(|a, b| {
        let weight = |name: &str| tuning.priority(name, model).weight;
        weight(b).total_cmp(&weight(a))
    });
    (open, passed)
}

/// The first of `open` whose view `accept` takes, and `passed` with why each
/// other key was passed over: a key after the one taken is listed only when
/// it has no view. `budget` is called once, and not at all when `open` is empty.
fn take_first(
    open: Vec<String>,
    mut passed: Passed,
    budget: &dyn Fn() -> BTreeMap<String, BudgetView>,
    accept: impl Fn(&BudgetView) -> std::result::Result<(), String>,
) -> (Option<(String, BudgetView)>, Passed) {
    if open.is_empty() {
        return (None, passed);
    }
    let views = budget();
    let mut took = None;
    for name in open {
        match views.get(&name) {
            Some(_) if took.is_some() => {}
            Some(view) => match accept(view) {
                Ok(()) => took = Some((name, view.clone())),
                Err(why) => passed.push((name, why)),
            },
            None => passed.push((name, "no budget view".to_string())),
        }
    }
    passed.sort();
    (took, passed)
}

/// Why `name` cannot take this turn whatever its budget, or `None`.
fn key_gate(
    claude: &ClaudeConfig,
    env: &dyn EnvSource,
    model: &str,
    exclude: &[String],
    name: &str,
    key: &ApiKeyConfig,
) -> Option<String> {
    if exclude.iter().any(|e| e == name) {
        return Some("set aside".to_string());
    }
    let account = Account::for_key(claude, name, env)?;
    if !account.has_credential() {
        return Some(format!(
            "no key file at {}",
            account.credential_path().display()
        ));
    }
    if !any_match(&key.models, model) {
        return Some("models do not match".to_string());
    }
    None
}

/// Why a key with this view is not in budget.
pub fn budget_reason(view: &BudgetView) -> String {
    if let Some(e) = &view.ledger_error {
        return format!("ledger unreadable: {e}");
    }
    match &view.exhausted {
        Some(flag) => format!("exhausted since {}", flag.at),
        None => format!(
            "${:.2} of ${:.2} spent, reserve ${:.2}",
            view.spent_usd, view.budget_usd, view.reserve_usd
        ),
    }
}

/// One configured key as `ccc which` shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyRow {
    pub name: String,
    pub view: Option<BudgetView>,
    pub models_match: bool,
    pub used: bool,
    /// Why the key would not be used; `None` when it would.
    pub why_not: Option<String>,
    /// The weight keys are tried by for the model; 1 when no knob sets one.
    pub weight: f64,
    /// The 0-based `by_model` rule `weight` came from, if any.
    pub weight_rule: Option<usize>,
    /// Whether the key names any `ahead_models`.
    pub ahead_set: bool,
    /// Whether the key's `ahead_models` match the model.
    pub ahead_match: bool,
    /// Why the `api-key-paced` stage did not take the key; `None` when it did.
    pub ahead_why_not: Option<String>,
}

/// Every configured key, in name order, against `choice`.
pub fn key_rows(
    claude: &ClaudeConfig,
    tuning: &Tuning,
    model: &str,
    choice: &Choice,
    views: &BTreeMap<String, BudgetView>,
) -> Vec<KeyRow> {
    claude
        .api_keys
        .iter()
        .map(|(name, key)| {
            let used = choice.account.profile == *name && choice.account.key_file().is_some();
            let why_not = (!used).then(|| match &choice.keys {
                KeyDecision::Ineligible => "keys are not eligible for this turn".to_string(),
                KeyDecision::Paced => format!("key {} was taken first", choice.account.profile),
                KeyDecision::ProfileWon => "a profile can take the work".to_string(),
                KeyDecision::UsageUnknown => "usage data is unavailable".to_string(),
                KeyDecision::Looked { took, passed } => passed
                    .iter()
                    .find(|(n, _)| n == name)
                    .map(|(_, why)| why.clone())
                    .unwrap_or_else(|| match took {
                        Some(took) => format!("key {took} was taken first"),
                        None => "not tried".to_string(),
                    }),
            });
            let ahead = tuning.ahead_models(name);
            let ahead_match = any_match(ahead, model);
            let ahead_why_not = match &choice.paced {
                PacedDecision::Looked {
                    took: Some(took), ..
                } if took == name => None,
                PacedDecision::Looked { took, passed } => Some(
                    passed
                        .iter()
                        .find(|(n, _)| n == name)
                        .map(|(_, why)| why.clone())
                        .unwrap_or_else(|| match took {
                            Some(took) => format!("key {took} was taken first"),
                            // Unreachable while the paced stage records in
                            // `passed` a reason for every key it does not take.
                            None => {
                                debug_assert!(false, "paced stage gave no reason for key {name}");
                                "no reason recorded".to_string()
                            }
                        }),
                ),
                // Not applicable with a matching key: keys were not eligible.
                PacedDecision::NotApplicable if ahead_match => {
                    Some("keys are not eligible for this turn".to_string())
                }
                PacedDecision::NotApplicable => Some("ahead_models do not match".to_string()),
            };
            let priority = tuning.priority(name, model);
            KeyRow {
                name: name.clone(),
                view: views.get(name).cloned(),
                models_match: any_match(&key.models, model),
                used,
                why_not,
                weight: priority.weight,
                weight_rule: priority.weight_rule,
                ahead_set: !ahead.is_empty(),
                ahead_match,
                ahead_why_not,
            }
        })
        .collect()
}

/// [`score_flagged`] with no flag in force, the configured Fable reserve and
/// the interactive reserve computed for `profiles`.
#[cfg(test)]
pub fn score_all(
    sel: &SelectionConfig,
    tuning: &Tuning,
    profiles: &[String],
    report: &UsageReport,
    model: &str,
    now: Timestamp,
) -> Vec<Scored> {
    let flags = BTreeMap::new();
    let holds = interactive_holds(sel, Some(report), &flags, profiles, now);
    score_flagged(
        sel,
        tuning,
        profiles,
        report,
        model,
        now,
        &flags,
        Holds {
            fable: sel.reserve_general_for_fable,
            interactive: true,
        },
        &holds,
    )
}

/// The note on every usable row of a pass that ignores a reserve the
/// configuration would apply.
const WITHOUT_RESERVE: &str = "scored without the Fable reserve (it zeroed every candidate)";

/// The note on every usable row of a pass that releases the interactive
/// reserve.
const WITHOUT_INTERACTIVE: &str =
    "scored without the interactive reserve (no other stage supplied an account)";

/// Score every candidate in one pass, a profile with a flag in force for the
/// model unusable before its snapshot is looked at, applying the holds `pass`
/// names (the interactive one from `holds`), then note why each usable one
/// below tier 1 is there. A pass for a non-Fable model without the Fable hold
/// while `reserve_general_for_fable` is on notes that on every usable row
/// first, then a pass without the interactive hold while something is held
/// notes that.
#[allow(clippy::too_many_arguments)]
pub fn score_flagged(
    sel: &SelectionConfig,
    tuning: &Tuning,
    profiles: &[String],
    report: &UsageReport,
    model: &str,
    now: Timestamp,
    flags: &BTreeMap<String, ProfileFlags>,
    pass: Holds,
    holds: &[ReserveHold],
) -> Vec<Scored> {
    let fable = any_match(&sel.fable_models, model);
    let mut scored = score_pass(
        sel, tuning, profiles, report, model, now, pass, holds, flags,
    );
    let unreserved = !fable && !pass.fable && sel.reserve_general_for_fable;
    let released = !pass.interactive && holds.iter().any(|h| h.held_pct > 0.0);
    for s in scored.iter_mut().filter(|s| s.usable) {
        if unreserved {
            s.notes.push(WITHOUT_RESERVE.into());
        }
        if released {
            s.notes.push(WITHOUT_INTERACTIVE.into());
        }
        note_tier(s);
    }
    scored
}

/// Tier 1 has 5-hour headroom and something to spend; a tier-2 profile gets a
/// note saying which way it fell short.
fn note_tier(s: &mut Scored) {
    if let Some(reason) = s.tier_two_reason() {
        s.notes.push(reason.into());
    }
}

#[allow(clippy::too_many_arguments)]
fn score_pass(
    sel: &SelectionConfig,
    tuning: &Tuning,
    profiles: &[String],
    report: &UsageReport,
    model: &str,
    now: Timestamp,
    pass: Holds,
    holds: &[ReserveHold],
    flags: &BTreeMap<String, ProfileFlags>,
) -> Vec<Scored> {
    let fable = any_match(&sel.fable_models, model);
    let hold_i = |profile: &str| {
        holds
            .iter()
            .filter(|h| pass.interactive && h.profile == profile)
            .map(|h| h.held_pct)
            .sum::<f64>()
    };
    profiles
        .iter()
        .map(
            |profile| match (flag_out(flags.get(profile), fable), report.profile(profile)) {
                (Some((out, reason)), _) => unscored(tuning, profile, model, out, reason),
                (None, None) => unscored(
                    tuning,
                    profile,
                    model,
                    Out::NoSnapshot,
                    "no usage snapshot published".to_string(),
                ),
                (None, Some(usage)) => {
                    score_one(sel, tuning, model, usage, now, pass.fable, hold_i(profile))
                }
            },
        )
        .collect()
}

/// A candidate with no numbers behind it: unusable, and the table says why.
fn unscored(tuning: &Tuning, profile: &str, model: &str, out: Out, reason: String) -> Scored {
    let (floor, knee) = tuning.ramp(profile);
    Scored {
        profile: profile.to_string(),
        util5: 0.0,
        general: None,
        fable: None,
        five_hour_floor_pct: floor,
        five_hour_knee_pct: knee,
        weight: tuning.priority(profile, model).weight,
        gate5: 0.0,
        score: 0.0,
        held: None,
        usable: false,
        reason: Some(reason),
        out: Some(out),
        notes: Vec::new(),
    }
}

/// One profile's score for `model`, holding back the Fable reserve when
/// `fable_hold` is set and `hold_i` points of general quota for interactive
/// sessions. A positive `hold_i` that covers the whole general remainder
/// scores 0 for every model, whatever `fable_general_ratio`.
fn score_one(
    sel: &SelectionConfig,
    tuning: &Tuning,
    model: &str,
    usage: &ProfileUsage,
    now: Timestamp,
    fable_hold: bool,
    hold_i: f64,
) -> Scored {
    let fable = any_match(&sel.fable_models, model);
    let f = features(sel, tuning, model, usage, now);
    let mut out = Scored {
        profile: usage.profile.clone(),
        util5: f.util5,
        general: f.general,
        fable: f.fable,
        five_hour_floor_pct: f.floor,
        five_hour_knee_pct: f.knee,
        weight: f.priority.weight,
        gate5: f.gate5,
        score: 0.0,
        held: None,
        usable: false,
        reason: None,
        out: None,
        notes: Vec::new(),
    };

    let spend = match eligible(sel, usage, now, &f, fable) {
        Ok(spend) => spend,
        Err((why, reason)) => {
            out.reason = Some(reason);
            out.out = Some(why);
            return out;
        }
    };

    let ratio = sel.fable_general_ratio;
    let general = match spend {
        Spend::Fable { general, .. } | Spend::General { general, .. } => general,
    };
    let remainder_g = 100.0 - general.util;
    let barred = hold_i > 0.0 && remainder_g - hold_i <= 0.0;
    let unweighted = match spend {
        _ if barred => {
            out.held = Some(Hold::Interactive);
            0.0
        }
        Spend::Fable { general, fable } => {
            let rate_g = (remainder_g - hold_i).max(0.0) / general.hours;
            let rate_f = (100.0 - fable.util) / fable.hours;
            // Fable spends both buckets, so the binding constraint is whichever
            // runs out first, expressed in Fable-bucket units.
            let general_in_fable_units = if ratio > 0.0 {
                rate_g / ratio
            } else {
                f64::INFINITY
            };
            f.gate5 * rate_f.min(general_in_fable_units)
        }
        Spend::General {
            general,
            reserve_against,
        } => {
            // An account with no Fable bucket has nothing to reserve for.
            let reserve_for_fable = match (fable_hold, reserve_against) {
                (true, Some(bucket_f)) => ratio * (100.0 - bucket_f.util),
                _ => 0.0,
            };
            let effective = remainder_g - reserve_for_fable - hold_i;
            if reserve_for_fable > 0.0 && effective <= 0.0 {
                out.held = Some(Hold::Fable);
            }
            f.gate5 * effective.max(0.0) / general.hours
        }
    };
    out.score = f.priority.weight * unweighted;
    out.usable = true;
    out.notes = knob_notes(&f);
    out
}

/// What the account's knobs did to its score, for a usable candidate: its
/// weight when not 1, then per bucket an override that moved its reset or was
/// not applied, each with the rule or global default it came from.
fn knob_notes(f: &Features) -> Vec<String> {
    let p = &f.priority;
    let mut notes: Vec<String> = weight_note(p.weight, p.weight_rule).into_iter().collect();
    let at = match p.weekly_reset {
        Some(crate::tuning::WeeklyReset::At(t)) => t.to_string(),
        _ => String::new(),
    };
    for (bucket, applied) in [("general", f.moved_g), ("Fable", f.moved_f)] {
        let note = match applied {
            None => continue,
            Some(ResetApplied::Moved { from, to }) if from == to => continue,
            Some(ResetApplied::Moved { from, to }) => format!(
                "{bucket} reset moved {} h earlier, to {to}",
                from.duration_since(to).as_secs_f64() / 3600.0
            ),
            Some(ResetApplied::NotApplied { reset, why }) => {
                let why = match why {
                    NotApplied::AfterReset => format!("after its reset {reset}"),
                    NotApplied::EarlierWeek => format!("its reset {reset} is in a later week"),
                };
                format!("weekly_reset_at {at} not applied to the {bucket} bucket: {why}")
            }
        };
        notes.push(format!("{note}{}", reset_suffix(p.reset_source)));
    }
    notes
}

/// The buckets one model draws on, in the shape that model requires.
enum Spend {
    /// A model that spends the general bucket only, plus the Fable bucket the
    /// reserve holds back for when the account has one.
    General {
        general: Bucket,
        reserve_against: Option<Bucket>,
    },
    /// A Fable model: both buckets, both known present.
    Fable { general: Bucket, fable: Bucket },
}

/// What a model spending `fable` may draw on for this profile, or why the
/// profile must not be used. Returns validated buckets so callers work with
/// values, not `Option`s.
fn eligible(
    sel: &SelectionConfig,
    usage: &ProfileUsage,
    now: Timestamp,
    f: &Features,
    fable: bool,
) -> Result<Spend, (Out, String)> {
    readable(sel, usage, now)?;
    if f.gate5 <= 0.0 {
        return Err((
            Out::FiveHourFloor,
            format!(
                "the 5-hour window is at or below its floor ({:.1} % left, floor {} %)",
                100.0 - f.util5,
                f.floor
            ),
        ));
    }
    // Every model spends the general bucket.
    let Some(general) = f.general else {
        return Err((
            Out::NoGeneralWindow,
            "no general weekly window in the snapshot".to_string(),
        ));
    };
    if !fable {
        return Ok(Spend::General {
            general,
            reserve_against: f.fable,
        });
    }
    let Some(fable) = f.fable else {
        return Err((
            Out::NoFableWindow,
            "no Fable weekly window in the snapshot".to_string(),
        ));
    };
    Ok(Spend::Fable { general, fable })
}

/// Whether the snapshot can be read at all: login `Ok`, not carried forward,
/// and no older than `stale_grace_s`.
fn readable(
    sel: &SelectionConfig,
    usage: &ProfileUsage,
    now: Timestamp,
) -> Result<(), (Out, String)> {
    if usage.auth != AuthState::Ok {
        return Err((Out::Auth, format!("auth is {}", usage.auth.as_str())));
    }
    if let Some(why) = &usage.stale_reason {
        // The daemon's text, which can quote an upstream error body, reaches
        // the terminal through `ccc which` and the fallback diagnostic.
        return Err((
            Out::CarriedForward,
            format!("the reading is carried forward ({})", sanitize(why)),
        ));
    }
    let age = now.duration_since(usage.updated_at).as_secs_f64();
    if age > sel.stale_grace_s as f64 {
        return Err((
            Out::Stale,
            format!(
                "the reading is {:.0} min old (grace {} s)",
                age / 60.0,
                sel.stale_grace_s
            ),
        ));
    }
    Ok(())
}

/// The weekly bucket a refusal with no reset time spent, by this reading, and
/// the published reset its flag runs to. The refused `bucket`'s window
/// counts as spent when it reads at least [`READING_CEILING_PCT`] and
/// publishes a reset after `now`; for `fable` the general window is checked
/// next, since a Fable turn spends both. `Ok(None)` for `five_hour` and when
/// no window checked is spent; `Err` with the reason for a reading selection
/// would not score.
pub fn spent_weekly(
    sel: &SelectionConfig,
    usage: &ProfileUsage,
    bucket: &str,
    now: Timestamp,
) -> Result<Option<(&'static str, Timestamp)>, String> {
    readable(sel, usage, now).map_err(|(_, why)| why)?;
    let general = (limits::GENERAL, &sel.general_windows);
    let order = match bucket {
        limits::GENERAL => vec![general],
        limits::FABLE => vec![(limits::FABLE, &sel.fable_windows), general],
        _ => Vec::new(),
    };
    Ok(order.into_iter().find_map(|(spent, patterns)| {
        let w = tightest(usage, patterns)?;
        let reset = w.resets_at.filter(|t| *t > now)?;
        (w.utilization >= READING_CEILING_PCT).then_some((spent, reset))
    }))
}

/// The tightest general weekly window and its reset: as published, or
/// `now + 168 h` for a window published without one.
fn general_window<'a>(
    sel: &SelectionConfig,
    usage: &'a ProfileUsage,
    now: Timestamp,
) -> Option<(&'a crate::usage::UsageWindow, Timestamp)> {
    tightest(usage, &sel.general_windows).map(|w| (w, w.resets_at.unwrap_or(week_from(now))))
}

/// `now + 168 h`: the stand-in reset for a weekly window published without one.
fn week_from(now: Timestamp) -> Timestamp {
    now.checked_add(SignedDuration::from_hours(WEEK_HOURS))
        .unwrap_or(now)
}

fn features(
    sel: &SelectionConfig,
    tuning: &Tuning,
    model: &str,
    usage: &ProfileUsage,
    now: Timestamp,
) -> Features {
    // An absent 5-hour window is a window nothing has been spent in yet.
    let util5 = usage.window(FIVE_HOUR).map(spent_pct).unwrap_or(0.0);

    let priority = tuning.priority(&usage.profile, model);
    // The override moves each bucket's reset before the floor applies, so a
    // moved reset already past counts as `min_time_left_h`.
    let applied = |reset: Timestamp| priority.weekly_reset.map(|r| r.apply(reset));
    let effective =
        |reset: Timestamp, applied: Option<ResetApplied>| applied.map_or(reset, |a| a.effective());

    let published_g = general_window(sel, usage, now);
    let window_g = published_g.map(|(w, _)| w);
    let reset_g = published_g.map_or_else(|| week_from(now), |(_, r)| r);
    let moved_g = window_g.and_then(|_| applied(reset_g));
    let general = window_g.map(|w| {
        let resets_at = effective(reset_g, moved_g);
        Bucket {
            util: spent_pct(w),
            hours: hours_until(now, resets_at, sel.min_time_left_h),
            resets_at,
        }
    });
    let window_f = tightest(usage, &sel.fable_windows);
    let reset_f = window_f.map(|w| w.resets_at.unwrap_or(reset_g));
    let moved_f = reset_f.and_then(applied);
    let fable = window_f.zip(reset_f).map(|(w, reset)| {
        let resets_at = effective(reset, moved_f);
        Bucket {
            util: spent_pct(w),
            hours: hours_until(now, resets_at, sel.min_time_left_h),
            resets_at,
        }
    });

    let (floor, knee) = tuning.ramp(&usage.profile);
    Features {
        util5,
        floor,
        knee,
        gate5: gate5(floor, knee, util5),
        general,
        fable,
        priority,
        moved_g,
        moved_f,
    }
}

/// The most a reading counts as spent, in percent. The usage endpoint rounds,
/// so a published 100 % can still have quota behind it: a reading is never
/// treated as spent, and only an exhausted flag, raised by a real refusal,
/// takes a bucket out.
pub(crate) const READING_CEILING_PCT: f64 = 99.9;

/// The percent of `w` spent, as selection scores it: the published value,
/// capped at [`READING_CEILING_PCT`].
fn spent_pct(w: &crate::usage::UsageWindow) -> f64 {
    w.utilization.min(READING_CEILING_PCT)
}

/// The tightest (highest-utilisation) window matching any of `patterns`. The
/// weekly keys are scoped per model and come and go, so they are matched as
/// globs and pooled rather than named.
fn tightest<'a>(
    usage: &'a ProfileUsage,
    patterns: &[String],
) -> Option<&'a crate::usage::UsageWindow> {
    usage
        .windows
        .iter()
        .filter(|w| any_match(patterns, &w.key))
        .max_by(|a, b| a.utilization.total_cmp(&b.utilization))
}

/// A linear ramp on 5-hour headroom: 0 at or below `floor`, 1 at or above
/// `knee`, both in remaining percent. Zero makes a profile unusable outright.
fn gate5(floor: f64, knee: f64, util5: f64) -> f64 {
    let remaining = 100.0 - util5;
    let span = knee - floor;
    if span <= 0.0 {
        return if remaining > floor { 1.0 } else { 0.0 };
    }
    ((remaining - floor) / span).clamp(0.0, 1.0)
}

/// A last-ditch floor on hours-until-reset. `min_time_left_h` is validated to be
/// positive, so this only catches a caller that built a config by hand; it keeps
/// a rate from dividing by zero and poisoning every comparison with `NaN`.
const MIN_HOURS: f64 = 1e-6;

fn hours_until(now: Timestamp, at: Timestamp, floor_h: f64) -> f64 {
    let hours = at.duration_since(now).as_secs_f64() / 3600.0;
    hours.max(floor_h).max(MIN_HOURS)
}

/// The usable profile in the best tier with the highest score; ties go to the
/// earlier one, which is configured preference order. `None` when nothing is
/// usable.
fn best_of(scored: &[Scored]) -> Option<String> {
    let mut best: Option<&Scored> = None;
    for s in scored.iter().filter(|s| s.usable) {
        let better = best.is_none_or(|b| {
            let (tier, best_tier) = (s.candidate_tier(), b.candidate_tier());
            tier < best_tier || (tier == best_tier && s.score > b.score)
        });
        if better {
            best = Some(s);
        }
    }
    best.map(|s| s.profile.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ClaudeAuth;
    use crate::tuning::{AccountLayer, Priority, TuningLayer, WeeklyReset};
    use crate::usage::UsageWindow;

    fn tun() -> Tuning {
        Tuning::default()
    }

    /// The default `Tuning` with `account`'s layer over it.
    fn tuned(account: &str, layer: AccountLayer) -> Tuning {
        Tuning::default().overlay(&TuningLayer {
            accounts: BTreeMap::from([(account.to_string(), layer)]),
            ..TuningLayer::default()
        })
    }

    fn now() -> Timestamp {
        "2026-09-18T12:00:00Z".parse().unwrap()
    }

    fn at(hours: i64) -> Option<Timestamp> {
        Some(
            now()
                .checked_add(SignedDuration::from_hours(hours))
                .unwrap(),
        )
    }

    fn window(key: &str, utilization: f64, resets_in_h: i64) -> UsageWindow {
        UsageWindow {
            key: key.to_string(),
            utilization,
            resets_at: at(resets_in_h),
        }
    }

    /// A live-shaped snapshot: 5-hour, general weekly and Fable weekly.
    fn profile(name: &str, util5: f64, util_g: f64, util_f: Option<f64>) -> ProfileUsage {
        let mut windows = vec![
            window(FIVE_HOUR, util5, 3),
            window("seven_day", util_g, 100),
        ];
        if let Some(f) = util_f {
            windows.push(window("7-day_fable", f, 100));
        }
        ProfileUsage {
            profile: name.to_string(),
            auth: AuthState::Ok,
            stale_reason: None,
            updated_at: now(),
            windows,
        }
    }

    fn report(profiles: Vec<ProfileUsage>) -> UsageReport {
        UsageReport {
            profiles,
            daemon_status: Some("online".to_string()),
        }
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn live() -> UsageReport {
        report(vec![
            profile("team03", 31.0, 86.0, Some(77.0)),
            profile("team04", 19.0, 90.0, Some(83.0)),
            profile("personal", 0.0, 7.0, None),
        ])
    }

    #[test]
    fn the_five_hour_gate_ramps_between_floor_and_knee() {
        let (floor, knee) = tun().ramp("any");
        assert_eq!(gate5(floor, knee, 99.0), 0.0);
        assert_eq!(gate5(floor, knee, 85.0), 1.0);
        assert_eq!(gate5(floor, knee, 0.0), 1.0);
        assert!((gate5(floor, knee, 92.0) - 0.5).abs() < 1e-9);
        assert_eq!(gate5(floor, knee, 99.5), 0.0);
    }

    #[test]
    fn a_collapsed_ramp_is_a_step_at_the_floor() {
        // floor == knee leaves no ramp to interpolate over: anything above the
        // floor scores 1, anything at or below it scores 0.
        assert_eq!(gate5(10.0, 10.0, 89.0), 1.0);
        assert_eq!(gate5(10.0, 10.0, 90.0), 0.0);
        assert_eq!(gate5(10.0, 10.0, 95.0), 0.0);
        assert!(gate5(10.0, 10.0, 0.0).is_finite());

        // An inverted ramp is refused by config validation, but the scorer
        // still answers a step rather than a negative or NaN gate.
        assert_eq!(gate5(15.0, 5.0, 80.0), 1.0);
        assert_eq!(gate5(15.0, 5.0, 90.0), 0.0);
    }

    #[test]
    fn a_zero_ratio_means_general_quota_never_binds_fable_work() {
        // With the ratio off, Fable work costs nothing from the general bucket,
        // so the Fable rate alone decides — and the score stays finite.
        let mut sel = SelectionConfig::default();
        sel.fable_general_ratio = 0.0;
        let usage = profile("team03", 0.0, 99.0, Some(50.0));
        let scored = score_one(&sel, &tun(), FABLE, &usage, now(), true, 0.0);
        assert!(scored.usable);
        assert!(scored.score.is_finite(), "{}", scored.score);
        let expected = (100.0 - 50.0) / 100.0;
        assert!((scored.score - expected).abs() < 1e-9, "{}", scored.score);

        let plain = score_one(&sel, &tun(), OPUS, &usage, now(), true, 0.0);
        assert!(
            (plain.score - (100.0 - 99.0) / 100.0).abs() < 1e-9,
            "{}",
            plain.score
        );
    }

    #[test]
    fn a_reset_already_past_cannot_divide_by_zero() {
        // A daemon that carries an expired reset for a few minutes, under a
        // hand-built config with no floor, must still produce a finite score.
        let mut sel = SelectionConfig::default();
        sel.min_time_left_h = 0.0;
        let usage = ProfileUsage {
            profile: "team03".into(),
            auth: AuthState::Ok,
            stale_reason: None,
            updated_at: now(),
            windows: vec![
                window(FIVE_HOUR, 0.0, 3),
                window("seven_day", 100.0, -1),
                window("7-day_fable", 100.0, -1),
            ],
        };
        let scored = score_one(&sel, &tun(), OPUS, &usage, now(), true, 0.0);
        assert!(scored.score.is_finite(), "{}", scored.score);
        let fable = score_one(&sel, &tun(), FABLE, &usage, now(), true, 0.0);
        assert!(fable.score.is_finite(), "{}", fable.score);
    }

    #[test]
    fn general_windows_pool_tightest_wins_and_fable_matches_its_own_globs() {
        let sel = SelectionConfig::default();
        let usage = ProfileUsage {
            profile: "team03".into(),
            auth: AuthState::Ok,
            stale_reason: None,
            updated_at: now(),
            windows: vec![
                window(FIVE_HOUR, 10.0, 3),
                window("seven_day", 40.0, 100),
                window("7-day_opus_4_8", 70.0, 50),
                window("7-day_fable", 77.0, 100),
            ],
        };
        let f = features(&sel, &tun(), "m", &usage, now());
        let g = f.general.unwrap();
        assert_eq!(g.util, 70.0);
        assert!((g.hours - 50.0).abs() < 1e-9);
        let b = f.fable.unwrap();
        assert_eq!(b.util, 77.0);
        assert!((b.hours - 100.0).abs() < 1e-9);
    }

    #[test]
    fn a_missing_weekly_window_is_a_bucket_the_account_does_not_have() {
        let sel = SelectionConfig::default();
        let usage = ProfileUsage {
            profile: "personal".into(),
            auth: AuthState::Ok,
            stale_reason: None,
            updated_at: now(),
            windows: vec![window(FIVE_HOUR, 0.0, 3), window("seven_day", 7.0, 24)],
        };
        let f = features(&sel, &tun(), "m", &usage, now());
        assert_eq!(f.fable, None);
        let g = f.general.unwrap();
        assert_eq!(g.util, 7.0);
        assert!((g.hours - 24.0).abs() < 1e-9);

        let bare = ProfileUsage {
            windows: vec![window(FIVE_HOUR, 0.0, 3)],
            ..usage
        };
        let f = features(&sel, &tun(), "m", &bare, now());
        assert_eq!(f.general, None);
        assert_eq!(f.fable, None);
    }

    #[test]
    fn a_present_weekly_window_without_a_reset_gets_a_full_week() {
        let sel = SelectionConfig::default();
        let usage = ProfileUsage {
            profile: "team03".into(),
            auth: AuthState::Ok,
            stale_reason: None,
            updated_at: now(),
            windows: vec![
                window(FIVE_HOUR, 0.0, 3),
                UsageWindow {
                    resets_at: None,
                    ..window("seven_day", 7.0, 0)
                },
                UsageWindow {
                    resets_at: None,
                    ..window("7-day_fable", 9.0, 0)
                },
            ],
        };
        let f = features(&sel, &tun(), "m", &usage, now());
        assert!((f.general.unwrap().hours - WEEK_HOURS as f64).abs() < 1e-9);
        assert!((f.fable.unwrap().hours - WEEK_HOURS as f64).abs() < 1e-9);
    }

    #[test]
    fn a_fable_window_without_a_reset_runs_on_the_general_windows_clock() {
        let sel = SelectionConfig::default();
        let usage = ProfileUsage {
            profile: "team03".into(),
            auth: AuthState::Ok,
            stale_reason: None,
            updated_at: now(),
            windows: vec![
                window(FIVE_HOUR, 0.0, 3),
                window("seven_day", 7.0, 50),
                UsageWindow {
                    resets_at: None,
                    ..window("7-day_fable", 9.0, 0)
                },
            ],
        };
        let f = features(&sel, &tun(), "m", &usage, now());
        assert!((f.general.unwrap().hours - 50.0).abs() < 1e-9);
        assert!(
            (f.fable.unwrap().hours - 50.0).abs() < 1e-9,
            "{:?}",
            f.fable
        );
    }

    #[test]
    fn an_absent_five_hour_window_is_an_unspent_one() {
        let sel = SelectionConfig::default();
        let usage = ProfileUsage {
            profile: "team03".into(),
            auth: AuthState::Ok,
            stale_reason: None,
            updated_at: now(),
            windows: vec![window("seven_day", 40.0, 100)],
        };
        let f = features(&sel, &tun(), "m", &usage, now());
        assert_eq!(f.util5, 0.0);
        assert_eq!(f.gate5, 1.0);
        assert!(score_one(&sel, &tun(), OPUS, &usage, now(), true, 0.0).usable);
    }

    #[test]
    fn a_fable_model_cannot_use_an_account_without_a_fable_window() {
        let sel = SelectionConfig::default();
        let usage = profile("personal", 0.0, 7.0, None);
        let s = score_one(&sel, &tun(), FABLE, &usage, now(), true, 0.0);
        assert!(!s.usable);
        assert!(s.reason.as_deref().unwrap().contains("Fable"), "{s:?}");
        assert_eq!(s.score, 0.0);

        assert!(score_one(&sel, &tun(), OPUS, &usage, now(), true, 0.0).usable);
    }

    #[test]
    fn no_general_window_makes_a_profile_unusable_for_every_model() {
        let sel = SelectionConfig::default();
        let usage = ProfileUsage {
            profile: "team03".into(),
            auth: AuthState::Ok,
            stale_reason: None,
            updated_at: now(),
            windows: vec![window(FIVE_HOUR, 0.0, 3), window("7-day_fable", 10.0, 100)],
        };
        for fable in [false, true] {
            let s = score_one(
                &sel,
                &tun(),
                if fable { FABLE } else { OPUS },
                &usage,
                now(),
                true,
                0.0,
            );
            assert!(!s.usable, "{fable}");
            assert!(
                s.reason.as_deref().unwrap().contains("general weekly"),
                "{s:?}"
            );
        }
    }

    #[test]
    fn the_reserve_holds_nothing_back_for_an_account_with_no_fable_bucket() {
        let sel = SelectionConfig::default();
        // 60% of the general bucket left over 100h, and no Fable bucket to
        // reserve any of it for.
        let s = score_one(
            &sel,
            &tun(),
            OPUS,
            &profile("a", 0.0, 40.0, None),
            now(),
            true,
            0.0,
        );
        assert!((s.score - 0.6).abs() < 1e-9, "{s:?}");
    }

    #[test]
    fn scoring_knows_which_buckets_the_model_spends() {
        let sel = SelectionConfig::default();
        let usable = |model: &str| {
            score_all(&sel, &tun(), &names(&["personal"]), &live(), model, now()).remove(0)
        };
        assert!(usable("claude-opus-5[1M]").usable);
        let fable = usable("claude-fable-5-1[1m]");
        assert!(!fable.usable);
        assert!(
            fable.reason.as_deref().unwrap().contains("Fable"),
            "{fable:?}"
        );
    }

    #[test]
    fn hours_until_is_floored_so_an_imminent_reset_cannot_explode_a_rate() {
        let sel = SelectionConfig::default();
        let usage = ProfileUsage {
            windows: vec![window(FIVE_HOUR, 0.0, 1), window("seven_day", 50.0, 0)],
            ..profile("team03", 0.0, 50.0, None)
        };
        let f = features(&sel, &tun(), "m", &usage, now());
        assert_eq!(f.general.unwrap().hours, sel.min_time_left_h);
    }

    #[test]
    fn every_unusable_reason_excludes_the_profile() {
        let sel = SelectionConfig::default();
        let cases: Vec<(ProfileUsage, &str)> = vec![
            (
                ProfileUsage {
                    auth: AuthState::Stale,
                    ..profile("a", 0.0, 0.0, None)
                },
                "auth is stale",
            ),
            (
                ProfileUsage {
                    stale_reason: Some("rate limited by the API".to_string()),
                    ..profile("a", 0.0, 0.0, None)
                },
                "the reading is carried forward (rate limited by the API)",
            ),
            (
                ProfileUsage {
                    updated_at: now().checked_sub(SignedDuration::from_hours(2)).unwrap(),
                    ..profile("a", 0.0, 0.0, None)
                },
                "old",
            ),
            (
                profile("a", 99.5, 0.0, None),
                "5-hour window is at or below its floor (0.5 % left, floor 1 %)",
            ),
            (
                // 0.6 % left must not print as the 1 % floor it is below.
                profile("a", 99.4, 0.0, None),
                "5-hour window is at or below its floor (0.6 % left, floor 1 %)",
            ),
            (
                ProfileUsage {
                    windows: vec![window(FIVE_HOUR, 0.0, 3)],
                    ..profile("a", 0.0, 0.0, None)
                },
                "no general weekly window",
            ),
        ];
        for (usage, expected) in cases {
            let s = score_one(&sel, &tun(), OPUS, &usage, now(), true, 0.0);
            assert!(!s.usable, "{expected}");
            assert_eq!(s.score, 0.0);
            let reason = s.reason.unwrap();
            assert!(
                reason.contains(expected),
                "{reason} does not mention {expected}"
            );
        }

        let usage = ProfileUsage {
            stale_reason: Some("rate\nlimited\r\x1b[2J".to_string()),
            ..profile("a", 0.0, 0.0, None)
        };
        let reason = score_one(&sel, &tun(), OPUS, &usage, now(), true, 0.0)
            .reason
            .unwrap();
        assert_eq!(
            reason,
            "the reading is carried forward (rate\\nlimited\\r\\x1b[2J)"
        );

        // The Fable bucket only excludes a profile from Fable work.
        let s = score_one(
            &sel,
            &tun(),
            FABLE,
            &profile("a", 0.0, 0.0, None),
            now(),
            true,
            0.0,
        );
        assert!(!s.usable);
        assert_eq!(s.score, 0.0);
        let reason = s.reason.unwrap();
        assert!(reason.contains("no Fable weekly window"), "{reason}");
    }

    #[test]
    fn a_fable_model_is_bound_by_whichever_bucket_runs_out_first() {
        let sel = SelectionConfig::default();
        // General 60% left over 100h = 0.6%/h; in Fable units 1.2%/h. Fable has
        // 20% left over 100h = 0.2%/h, so Fable binds.
        let fable_binds = score_one(
            &sel,
            &tun(),
            FABLE,
            &profile("a", 0.0, 40.0, Some(80.0)),
            now(),
            true,
            0.0,
        );
        assert!((fable_binds.score - 0.2).abs() < 1e-9);

        // Fable 90% left (0.9%/h) but general only 10% left: 0.1%/h general is
        // 0.2%/h of Fable, which binds instead.
        let general_binds = score_one(
            &sel,
            &tun(),
            FABLE,
            &profile("a", 0.0, 90.0, Some(10.0)),
            now(),
            true,
            0.0,
        );
        assert!((general_binds.score - 0.2).abs() < 1e-9);

        // The gate damps the whole score.
        let gated = score_one(
            &sel,
            &tun(),
            FABLE,
            &profile("a", 92.0, 40.0, Some(80.0)),
            now(),
            true,
            0.0,
        );
        assert!((gated.score - 0.1).abs() < 1e-9);
    }

    #[test]
    fn a_fable_model_is_recognised_by_the_model_globs() {
        let sel = SelectionConfig::default();
        let r = report(vec![profile("a", 0.0, 40.0, Some(80.0))]);
        let fable = &score_all(
            &sel,
            &tun(),
            &names(&["a"]),
            &r,
            "claude-fable-5-1[1m]",
            now(),
        )[0];
        let general = &score_all(&sel, &tun(), &names(&["a"]), &r, "claude-opus-5[1M]", now())[0];
        assert!((fable.score - 0.2).abs() < 1e-9);
        // Non-Fable sees 60% general less the 0.5 × 20% Fable reserve = 50%.
        assert!((general.score - 0.5).abs() < 1e-9);
    }

    #[test]
    fn the_reserve_falls_back_to_unreserved_when_it_zeroes_everyone() {
        let sel = SelectionConfig::default();
        // 20% general left, 90% Fable left: the reserve wants 45% and there is
        // not that much, so reserved scoring gives every candidate zero.
        let r = report(vec![
            profile("a", 0.0, 80.0, Some(10.0)),
            profile("b", 0.0, 90.0, Some(10.0)),
        ]);
        let held = score_all(
            &sel,
            &tun(),
            &names(&["a", "b"]),
            &r,
            "claude-opus-5[1M]",
            now(),
        );
        assert!(held
            .iter()
            .all(|s| s.usable && s.score == 0.0 && s.held == Some(Hold::Fable)));
        assert_eq!(held[0].notes, vec![HELD_FOR_FABLE]);
        let scored = score_unreserved(&sel, &names(&["a", "b"]), &r, "claude-opus-5[1M]");
        assert!(scored.iter().all(|s| s.held.is_none()));
        assert!((scored[0].score - 0.2).abs() < 1e-9, "{:?}", scored[0]);
        assert!((scored[1].score - 0.1).abs() < 1e-9);
        assert!(scored[0]
            .note()
            .unwrap()
            .contains("without the Fable reserve"));
        assert_eq!(scored[0].reason, None);
        // The re-score's survivors are tiered like any other candidates.
        assert_eq!(scored[0].tier(), Some(1));
        assert_eq!(scored[1].tier(), Some(1));
        assert_eq!(best_of(&scored).as_deref(), Some("a"));

        // With the reserve off in config there is no second pass and no note.
        let mut sel = sel;
        sel.reserve_general_for_fable = false;
        let scored = score_all(
            &sel,
            &tun(),
            &names(&["a", "b"]),
            &r,
            "claude-opus-5[1M]",
            now(),
        );
        assert!((scored[0].score - 0.2).abs() < 1e-9);
        assert_eq!(scored[0].note(), None);
    }

    #[test]
    fn the_live_snapshots_pick_the_least_loaded_account() {
        let sel = SelectionConfig::default();
        let scored = score_all(
            &sel,
            &tun(),
            &names(&["team03", "team04", "personal"]),
            &live(),
            "claude-opus-5[1M]",
            now(),
        );
        assert!(scored.iter().all(|s| s.usable), "{scored:?}");
        assert_eq!(best_of(&scored).as_deref(), Some("personal"));

        // On a Fable model personal is out: it has no Fable bucket to spend.
        let scored = score_all(
            &sel,
            &tun(),
            &names(&["team03", "team04", "personal"]),
            &live(),
            "claude-fable-5-1[1m]",
            now(),
        );
        let personal = scored.iter().find(|s| s.profile == "personal").unwrap();
        assert!(!personal.usable, "{personal:?}");
        assert!(
            personal.reason.as_deref().unwrap().contains("Fable"),
            "{personal:?}"
        );
        assert_eq!(best_of(&scored).as_deref(), Some("team03"));
        // team03 has more of both buckets left than team04.
        let t3 = scored.iter().find(|s| s.profile == "team03").unwrap();
        let t4 = scored.iter().find(|s| s.profile == "team04").unwrap();
        assert!(t3.score > t4.score, "{t3:?} vs {t4:?}");
    }

    #[test]
    fn ties_go_to_configured_order_and_an_all_zero_table_has_no_winner() {
        let sel = SelectionConfig::default();
        let r = report(vec![
            profile("b", 10.0, 50.0, Some(0.0)),
            profile("a", 10.0, 50.0, Some(0.0)),
        ]);
        let scored = score_all(
            &sel,
            &tun(),
            &names(&["a", "b"]),
            &r,
            "claude-opus-5[1M]",
            now(),
        );
        assert_eq!(scored[0].score, scored[1].score);
        assert_eq!(best_of(&scored).as_deref(), Some("a"));

        let none_usable = score_all(
            &sel,
            &tun(),
            &names(&["missing"]),
            &r,
            "claude-opus-5[1M]",
            now(),
        );
        assert_eq!(best_of(&none_usable), None);
        assert!(none_usable[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("no usage snapshot"));
    }

    /// The `fable-reserve` stage's pass: no flag in force, the Fable reserve
    /// ignored and the interactive one kept.
    fn score_unreserved(
        sel: &SelectionConfig,
        profiles: &[String],
        report: &UsageReport,
        model: &str,
    ) -> Vec<Scored> {
        let holds = interactive_holds(sel, Some(report), &BTreeMap::new(), profiles, now());
        score_flagged(
            sel,
            &tun(),
            profiles,
            report,
            model,
            now(),
            &BTreeMap::new(),
            Holds {
                fable: false,
                interactive: true,
            },
            &holds,
        )
    }

    /// A usable candidate with the given gate and score, noted as scoring
    /// would note it.
    fn candidate(name: &str, gate5: f64, score: f64) -> Scored {
        let mut s = Scored {
            profile: name.to_string(),
            util5: 0.0,
            general: None,
            fable: None,
            five_hour_floor_pct: 1.0,
            five_hour_knee_pct: 15.0,
            weight: 1.0,
            gate5,
            score,
            held: None,
            usable: true,
            reason: None,
            out: None,
            notes: Vec::new(),
        };
        note_tier(&mut s);
        s
    }

    #[test]
    fn an_account_above_its_knee_beats_one_in_its_ramp_whatever_the_scores() {
        // The in-ramp candidate scores 40x higher and still loses.
        let ramp = candidate("ramp", 0.5, 2.0);
        let headroom = candidate("headroom", 1.0, 0.05);
        assert_eq!(ramp.tier(), Some(2));
        assert_eq!(headroom.tier(), Some(1));
        assert_eq!(
            best_of(&[ramp.clone(), headroom.clone()]).as_deref(),
            Some("headroom")
        );
        assert_eq!(best_of(&[headroom, ramp]).as_deref(), Some("headroom"));

        // Two in-ramp candidates rank by score.
        let deep = candidate("deep", 0.1, 0.3);
        let shallow = candidate("shallow", 0.9, 0.2);
        assert_eq!(
            best_of(&[shallow.clone(), deep.clone()]).as_deref(),
            Some("deep")
        );

        // An above-knee candidate that scores zero is tier 2 and ranks below a
        // positive in-ramp one.
        let zero = candidate("zero", 1.0, 0.0);
        assert_eq!(zero.tier(), Some(2));
        assert_eq!(
            best_of(&[zero.clone(), shallow.clone()]).as_deref(),
            Some("shallow")
        );

        // Equal tier and score: configured order.
        let twin = candidate("twin", 0.9, 0.2);
        assert_eq!(
            best_of(&[twin.clone(), shallow.clone()]).as_deref(),
            Some("twin")
        );
        assert_eq!(best_of(&[shallow, twin]).as_deref(), Some("shallow"));

        // Unusable profiles never win, whatever their fields say.
        let gone = Scored {
            usable: false,
            ..candidate("gone", 1.0, 9.0)
        };
        assert_eq!(best_of(&[gone, zero]).as_deref(), Some("zero"));
    }

    /// A `Tuning` whose `personal` profile sets its own floor and knee.
    fn with_override(floor: Option<f64>, knee: Option<f64>) -> Tuning {
        tuned(
            "personal",
            AccountLayer {
                five_hour_floor_pct: floor,
                five_hour_knee_pct: knee,
                ..AccountLayer::default()
            },
        )
    }

    #[test]
    fn a_per_profile_knee_hands_the_standard_seat_off_before_its_weekly_lead_runs_out() {
        // The 2026-09-18 snapshots with personal half way through its 5-hour
        // window: its weekly rate is ~30x the team seats'.
        let r = report(vec![
            profile("team03", 31.0, 86.0, Some(77.0)),
            profile("team04", 19.0, 90.0, Some(83.0)),
            profile("personal", 50.0, 7.0, None),
        ]);
        let all = names(&["team03", "team04", "personal"]);

        // Global knee only: 50% remaining is above the 15% knee, so personal is
        // tier 1 and its weekly lead wins.
        let sel = SelectionConfig::default();
        let scored = score_all(&sel, &tun(), &all, &r, "claude-opus-5[1M]", now());
        assert_eq!(best_of(&scored).as_deref(), Some("personal"));

        // Its own knee at 60% remaining puts it in its ramp, and a team seat
        // with headroom takes the work despite a far lower score.
        let tuning = with_override(None, Some(60.0));
        let scored = score_all(&sel, &tuning, &all, &r, "claude-opus-5[1M]", now());
        let personal = scored.iter().find(|s| s.profile == "personal").unwrap();
        let team03 = scored.iter().find(|s| s.profile == "team03").unwrap();
        assert_eq!(personal.tier(), Some(2), "{personal:?}");
        assert!(personal.score > team03.score, "{personal:?} vs {team03:?}");
        assert_eq!(best_of(&scored).as_deref(), Some("team03"));
    }

    #[test]
    fn per_profile_floor_and_knee_apply_to_that_profile_only() {
        let tuning = with_override(Some(20.0), Some(60.0));
        let personal = score_one(
            &SelectionConfig::default(),
            &tuning,
            OPUS,
            &profile("personal", 60.0, 7.0, None),
            now(),
            true,
            0.0,
        );
        assert_eq!(
            (personal.five_hour_floor_pct, personal.five_hour_knee_pct),
            (20.0, 60.0)
        );
        // 40% remaining, half way between floor 20 and knee 60.
        assert!((personal.gate5 - 0.5).abs() < 1e-9, "{personal:?}");
        let team = score_one(
            &SelectionConfig::default(),
            &tuning,
            OPUS,
            &profile("team03", 60.0, 7.0, None),
            now(),
            true,
            0.0,
        );
        assert_eq!(
            (team.five_hour_floor_pct, team.five_hour_knee_pct),
            (1.0, 15.0)
        );
        assert_eq!(team.gate5, 1.0);

        // At util5 85 personal is below its own floor and excluded; a team seat
        // at the same reading is still usable.
        let personal = score_one(
            &SelectionConfig::default(),
            &tuning,
            OPUS,
            &profile("personal", 85.0, 7.0, None),
            now(),
            true,
            0.0,
        );
        assert!(!personal.usable);
        assert!(
            personal.reason.as_deref().unwrap()
                == "the 5-hour window is at or below its floor (15.0 % left, floor 20 %)",
            "{personal:?}"
        );
        let team = score_one(
            &SelectionConfig::default(),
            &tuning,
            OPUS,
            &profile("team03", 85.0, 7.0, None),
            now(),
            true,
            0.0,
        );
        assert!(team.usable, "{team:?}");

        // Overriding the floor alone keeps the global knee.
        let tuning = with_override(Some(10.0), None);
        let personal = score_one(
            &SelectionConfig::default(),
            &tuning,
            OPUS,
            &profile("personal", 87.5, 7.0, None),
            now(),
            true,
            0.0,
        );
        assert!((personal.gate5 - 0.5).abs() < 1e-9, "{personal:?}");

        // A profile with no snapshot still reports its resolved knobs.
        let r = report(vec![]);
        let missing = &score_all(
            &SelectionConfig::default(),
            &tuning,
            &names(&["personal"]),
            &r,
            "m",
            now(),
        )[0];
        assert_eq!(missing.five_hour_floor_pct, 10.0);
        assert_eq!(missing.five_hour_knee_pct, 15.0);
        assert_eq!(missing.tier(), None);
    }

    #[test]
    fn tier_two_candidates_say_why_after_any_reserve_note() {
        let sel = SelectionConfig::default();
        let model = "claude-opus-5[1M]";

        // No reserve re-score: the tier note stands alone. A general bucket
        // read at 100 % keeps 0.1 points and a tier-1 place.
        let r = report(vec![
            profile("ramp", 92.0, 40.0, None),
            profile("full", 0.0, 100.0, None),
            profile("fine", 0.0, 40.0, None),
        ]);
        let scored = score_all(
            &sel,
            &tun(),
            &names(&["ramp", "full", "fine"]),
            &r,
            model,
            now(),
        );
        assert_eq!(scored[0].notes, vec!["in the 5-hour ramp"]);
        assert_eq!(scored[1].notes, Vec::<String>::new());
        assert_eq!(scored[1].tier(), Some(1));
        assert_eq!(scored[2].notes, Vec::<String>::new());
        assert_eq!(scored[2].tier(), Some(1));

        // The reserve zeroes all three, and each row it zeroed outside the
        // ramp says so.
        let r = report(vec![
            profile("ramp", 92.0, 80.0, Some(10.0)),
            profile("full", 0.0, 100.0, Some(10.0)),
            profile("fine", 0.0, 90.0, Some(10.0)),
        ]);
        let all = names(&["ramp", "full", "fine"]);
        let held = score_all(&sel, &tun(), &all, &r, model, now());
        assert_eq!(held[0].notes, vec!["in the 5-hour ramp"]);
        assert_eq!(held[1].notes, vec![HELD_FOR_FABLE]);
        assert_eq!(held[2].notes, vec![HELD_FOR_FABLE]);

        // Re-scored without it, the reserve note comes first and the tier
        // note follows.
        let scored = score_unreserved(&sel, &all, &r, model);
        let reserve = "scored without the Fable reserve (it zeroed every candidate)";
        assert_eq!(
            scored[0].note().unwrap(),
            format!("{reserve}; in the 5-hour ramp")
        );
        assert_eq!(scored[1].note().unwrap(), reserve);
        assert_eq!(scored[2].note().unwrap(), reserve);
        // ramp and fine both score 0.1 after the re-score; fine has headroom.
        assert!((scored[0].score - scored[2].score).abs() < 1e-9);
        assert_eq!(scored[2].tier(), Some(1));
        assert_eq!(best_of(&scored).as_deref(), Some("fine"));

        // Unusable profiles carry a reason and no tier note.
        let r = report(vec![profile("gone", 99.5, 40.0, None)]);
        let gone = &score_all(&sel, &tun(), &names(&["gone"]), &r, model, now())[0];
        assert!(gone.notes.is_empty());
        assert_eq!(gone.tier(), None);
    }

    fn priority(weight: Option<f64>, reset: Option<WeeklyReset>) -> Priority {
        Priority {
            weight,
            weekly_reset: reset,
        }
    }

    #[test]
    fn a_weight_scales_the_score_within_its_tier_only() {
        let sel = SelectionConfig::default();
        let r = report(vec![
            profile("a", 0.0, 40.0, Some(80.0)),
            profile("b", 0.0, 50.0, Some(80.0)),
            profile("ramp", 92.0, 0.0, None),
        ]);
        let all = names(&["a", "b", "ramp"]);
        let plain = score_all(&sel, &tun(), &all, &r, OPUS, now());
        assert_eq!(best_of(&plain).as_deref(), Some("a"));
        let heavy = |name: &str, w: f64| {
            let layer = AccountLayer {
                priority: priority(Some(w), None),
                ..AccountLayer::default()
            };
            tuned(name, layer)
        };
        for model in [OPUS, FABLE] {
            let base = score_all(&sel, &tun(), &all, &r, model, now());
            let scored = score_all(&sel, &heavy("b", 2.0), &all, &r, model, now());
            assert!(
                (scored[1].score - 2.0 * base[1].score).abs() < 1e-12,
                "{model}"
            );
            assert_eq!(scored[1].notes, vec!["weight 2"], "{model}");
            assert!(scored[0].notes.is_empty());
        }
        let scored = score_all(&sel, &heavy("b", 2.0), &all, &r, OPUS, now());
        assert_eq!(best_of(&scored).as_deref(), Some("b"));
        // A tier-2 profile weighted far above the rest stays in tier 2.
        let scored = score_all(&sel, &heavy("ramp", 1000.0), &all, &r, OPUS, now());
        assert_eq!(scored[2].tier(), Some(2));
        assert_eq!(scored[2].notes, vec!["weight 1000", "in the 5-hour ramp"]);
        assert_eq!(best_of(&scored).as_deref(), Some("a"));
    }

    #[test]
    fn a_weekly_reset_override_shortens_hours_and_says_so() {
        let sel = SelectionConfig::default();
        let usage = profile("p", 0.0, 40.0, Some(80.0));
        let with = |reset: WeeklyReset, rule: bool| {
            let p = priority(None, Some(reset));
            let layer = if rule {
                AccountLayer {
                    by_model: Some(vec![crate::tuning::ModelRule {
                        models: names(&["*fable*"]),
                        priority: p,
                    }]),
                    ..AccountLayer::default()
                }
            } else {
                AccountLayer {
                    priority: p,
                    ..AccountLayer::default()
                }
            };
            tuned("p", layer)
        };
        let early = WeeklyReset::EarlierBy(SignedDuration::from_hours(60));
        let s = score_one(&sel, &with(early, false), OPUS, &usage, now(), true, 0.0);
        assert!((s.general.unwrap().hours - 40.0).abs() < 1e-9);
        assert!((s.fable.unwrap().hours - 40.0).abs() < 1e-9);
        // 60% general less the 10% reserve, over 40 hours instead of 100.
        assert!((s.score - 50.0 / 40.0).abs() < 1e-9, "{s:?}");
        let to = at(40).unwrap();
        assert_eq!(s.general.unwrap().resets_at, to);
        assert_eq!(s.fable.unwrap().resets_at, to);
        assert_eq!(
            s.notes,
            vec![
                format!("general reset moved 60 h earlier, to {to}"),
                format!("Fable reset moved 60 h earlier, to {to}"),
            ]
        );

        // A zero offset, or an absolute time at the reset, moves nothing and
        // says nothing.
        for none in [
            WeeklyReset::EarlierBy(SignedDuration::ZERO),
            WeeklyReset::At(at(100).unwrap()),
        ] {
            let s = score_one(&sel, &with(none, false), OPUS, &usage, now(), true, 0.0);
            assert!((s.general.unwrap().hours - 100.0).abs() < 1e-9);
            assert!((s.fable.unwrap().hours - 100.0).abs() < 1e-9);
            assert!(s.notes.is_empty(), "{s:?}");
        }

        // A moved reset already past sits at the floor.
        let past = WeeklyReset::At(at(-1).unwrap());
        let s = score_one(&sel, &with(past, false), OPUS, &usage, now(), true, 0.0);
        assert_eq!(s.general.unwrap().hours, sel.min_time_left_h);
        assert_eq!(s.general.unwrap().resets_at, at(-1).unwrap());

        // A window published without a reset falls back to a week from now,
        // and that fallback is what an override is tested against.
        let mut bare = usage.clone();
        for w in &mut bare.windows {
            w.resets_at = None;
        }
        let s = score_one(&sel, &with(early, false), OPUS, &bare, now(), true, 0.0);
        assert!((s.general.unwrap().hours - 108.0).abs() < 1e-9);
        assert_eq!(s.general.unwrap().resets_at, at(108).unwrap());
        let s = score_one(&sel, &with(past, false), OPUS, &bare, now(), true, 0.0);
        assert!((s.general.unwrap().hours - WEEK_HOURS as f64).abs() < 1e-9);
        let week = at(WEEK_HOURS).unwrap();
        assert_eq!(
            s.notes,
            ["general", "Fable"].map(|b| format!(
                "weekly_reset_at {} not applied to the {b} bucket: its reset {week} is in a later week",
                at(-1).unwrap()
            ))
        );

        // An absolute time after the reset, or a week before it.
        let reset = at(100).unwrap();
        for (t, why) in [
            (at(101).unwrap(), format!("after its reset {reset}")),
            (
                at(-68).unwrap(),
                format!("its reset {reset} is in a later week"),
            ),
        ] {
            let s = score_one(
                &sel,
                &with(WeeklyReset::At(t), true),
                FABLE,
                &usage,
                now(),
                true,
                0.0,
            );
            assert!((s.general.unwrap().hours - 100.0).abs() < 1e-9);
            assert_eq!(
                s.notes,
                ["general", "Fable"].map(|b| format!(
                    "weekly_reset_at {t} not applied to the {b} bucket: {why} (by_model rule 1)"
                ))
            );
            // The rule is for Fable models only.
            let s = score_one(
                &sel,
                &with(WeeklyReset::At(t), true),
                OPUS,
                &usage,
                now(),
                true,
                0.0,
            );
            assert!(s.notes.is_empty(), "{s:?}");
        }
    }

    #[test]
    fn each_bucket_is_moved_against_its_own_reset_and_notes_keep_their_order() {
        let sel = SelectionConfig::default();
        // General resets in 100 h, Fable in 20 h; 92% of the 5-hour window
        // spent puts the profile in the ramp.
        let mut usage = profile("p", 92.0, 40.0, Some(80.0));
        usage.windows[2] = window("7-day_fable", 80.0, 20);
        let layer = |reset: WeeklyReset, by_model| AccountLayer {
            priority: priority(None, Some(reset)),
            by_model,
            ..AccountLayer::default()
        };

        // An absolute time inside the general week but after the Fable reset.
        let t = at(50).unwrap();
        let s = score_one(
            &sel,
            &tuned("p", layer(WeeklyReset::At(t), None)),
            OPUS,
            &usage,
            now(),
            true,
            0.0,
        );
        let (g, f) = (s.general.unwrap(), s.fable.unwrap());
        assert!((g.hours - 50.0).abs() < 1e-9);
        assert_eq!(g.resets_at, t);
        assert!((f.hours - 20.0).abs() < 1e-9);
        assert_eq!(f.resets_at, at(20).unwrap());
        assert_eq!(
            s.notes,
            vec![
                format!("general reset moved 50 h earlier, to {t}"),
                format!(
                    "weekly_reset_at {t} not applied to the Fable bucket: after its reset {}",
                    at(20).unwrap()
                ),
            ]
        );

        // An offset moves each bucket back from its own reset; a rule's
        // weight comes first, the reset notes next, the tier note last.
        let rules = vec![crate::tuning::ModelRule {
            models: names(&["*opus*"]),
            priority: priority(Some(2.0), None),
        }];
        let early = WeeklyReset::EarlierBy(SignedDuration::from_hours(10));
        let tuning = tuned("p", layer(early, Some(rules)));
        let s = &score_all(
            &sel,
            &tuning,
            &names(&["p"]),
            &report(vec![usage]),
            OPUS,
            now(),
        )[0];
        let (g, f) = (s.general.unwrap(), s.fable.unwrap());
        assert!((g.hours - 90.0).abs() < 1e-9);
        assert!((f.hours - 10.0).abs() < 1e-9);
        assert_eq!(s.tier(), Some(2));
        assert_eq!(
            s.notes,
            vec![
                "weight 2 (by_model rule 1)".to_string(),
                format!("general reset moved 10 h earlier, to {}", at(90).unwrap()),
                format!("Fable reset moved 10 h earlier, to {}", at(10).unwrap()),
                "in the 5-hour ramp".to_string(),
            ]
        );
    }

    /// The default `Tuning` with the global weekly-reset default at `h` hours.
    fn reset_default(h: i64) -> Tuning {
        Tuning::default().overlay(&TuningLayer {
            weekly_reset_earlier: Some(SignedDuration::from_hours(h)),
            ..TuningLayer::default()
        })
    }

    #[test]
    fn the_global_reset_default_moves_a_profile_without_a_table_and_says_so() {
        let sel = SelectionConfig::default();
        let usage = profile("p", 0.0, 40.0, Some(80.0));
        let s = score_one(&sel, &reset_default(2), OPUS, &usage, now(), true, 0.0);
        assert!((s.general.unwrap().hours - 98.0).abs() < 1e-9);
        assert!((s.fable.unwrap().hours - 98.0).abs() < 1e-9);
        let to = at(98).unwrap();
        assert_eq!(
            s.notes,
            ["general", "Fable"].map(|b| format!(
                "{b} reset moved 2 h earlier, to {to} ([claude.selection] weekly_reset_earlier_h)"
            ))
        );

        // A profile opting out with a zero offset of its own says nothing.
        let opted_out = reset_default(2).overlay(&TuningLayer {
            accounts: BTreeMap::from([(
                "p".to_string(),
                AccountLayer {
                    priority: priority(None, Some(WeeklyReset::EarlierBy(SignedDuration::ZERO))),
                    ..AccountLayer::default()
                },
            )]),
            ..TuningLayer::default()
        });
        let s = score_one(&sel, &opted_out, OPUS, &usage, now(), true, 0.0);
        assert!((s.general.unwrap().hours - 100.0).abs() < 1e-9);
        assert!(s.notes.is_empty(), "{s:?}");
    }

    /// `nearly` has 0.1 points of general quota left 1.1 h before its reset,
    /// and a Fable bucket `nearly_fable` percent used when given; `midweek`
    /// has 25.3 points 59.1 h before its.
    fn drain_scenario(
        nearly_fable: Option<f64>,
    ) -> (crate::testutil::TempDir, ClaudeConfig, UsageSource) {
        let dir = crate::testutil::TempDir::new("select-drain");
        for p in ["nearly", "midweek"] {
            dir.write_file(&format!("{p}.token"), "t\n", 0o600);
        }
        let cfg = claude_config(dir.path(), &["nearly", "midweek"]);
        let usage = |name: &str, util_g: f64, resets_in_h: f64| ProfileUsage {
            profile: name.to_string(),
            auth: AuthState::Ok,
            stale_reason: None,
            updated_at: now(),
            windows: vec![
                window(FIVE_HOUR, 0.0, 3),
                UsageWindow {
                    key: "seven_day".to_string(),
                    utilization: util_g,
                    resets_at: Some(
                        now()
                            .checked_add(SignedDuration::from_secs_f64(resets_in_h * 3600.0))
                            .unwrap(),
                    ),
                },
            ],
        };
        let mut nearly = usage("nearly", 99.9, 1.1);
        if let Some(f) = nearly_fable {
            nearly.windows.push(window("7-day_fable", f, 100));
        }
        let r = reported(vec![nearly, usage("midweek", 74.7, 59.1)]);
        (dir, cfg, r)
    }

    fn drain_pick(cfg: &ClaudeConfig, tuning: &Tuning, r: &UsageSource) -> Choice {
        pick_read(cfg, tuning, OPUS, r, &[], Accounts::default(), true)
            .0
            .unwrap()
    }

    fn row<'a>(choice: &'a Choice, name: &str) -> &'a Scored {
        choice.scored.iter().find(|s| s.profile == name).unwrap()
    }

    #[test]
    fn the_reset_default_and_the_floor_together_drain_a_nearly_spent_account() {
        let (_dir, mut cfg, r) = drain_scenario(None);

        // The defaults: no reset default, so the remainder loses.
        let c = drain_pick(&cfg, &tun(), &r);
        assert_eq!(c.account.profile, "midweek");
        assert!((row(&c, "nearly").general.unwrap().hours - 1.1).abs() < 1e-9);

        // The reset default under a 1.0 h floor still loses: 0.1 / 1.0.
        cfg.selection.min_time_left_h = 1.0;
        let c = drain_pick(&cfg, &reset_default(2), &r);
        assert_eq!(c.account.profile, "midweek");
        assert!((row(&c, "nearly").score - 0.1).abs() < 1e-9);

        // Both: 0.1 / 0.1.
        cfg.selection.min_time_left_h = SelectionConfig::default().min_time_left_h;
        let c = drain_pick(&cfg, &reset_default(2), &r);
        assert_eq!(c.account.profile, "nearly");
        let nearly = row(&c, "nearly");
        assert_eq!(nearly.general.unwrap().hours, 0.1);
        assert!((nearly.score - 1.0).abs() < 1e-9, "{nearly:?}");
    }

    #[test]
    fn the_fable_reserve_keeps_a_draining_account_from_non_fable_turns() {
        // 0.1 general left against 10.3 Fable: the reserve (0.5 × 10.3)
        // holds all of it, so the drain does not reach a non-Fable turn.
        let (_dir, mut cfg, r) = drain_scenario(Some(89.7));
        let c = drain_pick(&cfg, &reset_default(2), &r);
        assert_eq!(c.account.profile, "midweek");
        let nearly = row(&c, "nearly");
        assert_eq!(nearly.general.unwrap().hours, 0.1);
        assert_eq!((nearly.score, nearly.held), (0.0, Some(Hold::Fable)));

        cfg.selection.reserve_general_for_fable = false;
        let c = drain_pick(&cfg, &reset_default(2), &r);
        assert_eq!(c.account.profile, "nearly");
        assert!((row(&c, "nearly").score - 1.0).abs() < 1e-9);
    }

    #[test]
    fn the_reset_default_is_applied_to_a_selection_without_keys() {
        // The selection a launch makes: keys ineligible, the global offset
        // applied all the same.
        let (_dir, cfg, r) = drain_scenario(None);
        let c = pick_read(
            &cfg,
            &reset_default(2),
            OPUS,
            &r,
            &[],
            Accounts::default(),
            false,
        )
        .0
        .unwrap();
        assert_eq!(c.account.profile, "nearly");
        assert_eq!(c.keys, KeyDecision::Ineligible);
        let nearly = row(&c, "nearly");
        assert_eq!(nearly.general.unwrap().hours, 0.1);
        assert_eq!(nearly.notes.len(), 1, "{nearly:?}");
        assert!(
            nearly.notes[0].ends_with("([claude.selection] weekly_reset_earlier_h)"),
            "{nearly:?}"
        );
    }

    #[test]
    fn keys_are_tried_by_weight_then_name() {
        let dir = crate::testutil::TempDir::new("select-key-weight");
        let mut cfg = keyed(&dir, &["a"]);
        add_key(&dir, &mut cfg, "alpha", &["*"]);
        add_key(&dir, &mut cfg, "zulu", &["*"]);
        let usage = reported(vec![spent("a")]);
        let zulu = |rules: Option<Vec<crate::tuning::ModelRule>>| {
            tuned(
                "zulu",
                AccountLayer {
                    priority: priority(Some(2.0), None),
                    by_model: rules,
                    ..AccountLayer::default()
                },
            )
        };
        let views = all_at(&cfg, 10.0);
        let pick_a_spent = |t: &Tuning, model: &str, views: BTreeMap<String, BudgetView>| {
            pick_read(&cfg, t, model, &usage, &[], spent_read(views, &["a"]), true)
        };
        let (choice, _) = pick_a_spent(&zulu(None), OPUS, views.clone());
        let choice = choice.unwrap();
        took_key(&choice, "zulu");
        let rows = key_rows(&cfg, &zulu(None), OPUS, &choice, &views);
        assert_eq!(rows[0].why_not.as_deref(), Some("key zulu was taken first"));
        let weights: Vec<(&str, f64, Option<usize>)> = rows
            .iter()
            .map(|r| (r.name.as_str(), r.weight, r.weight_rule))
            .collect();
        assert_eq!(
            weights,
            vec![
                ("alpha", 1.0, None),
                ("team", 1.0, None),
                ("zulu", 2.0, None)
            ]
        );

        // Out of budget, the heavier key is passed over for name order.
        let mut low = views.clone();
        low.get_mut("zulu").unwrap().spent_usd = 410.0;
        let (choice, _) = pick_a_spent(&zulu(None), OPUS, low);
        took_key(&choice.unwrap(), "alpha");

        // A rule takes zulu's weight back down for Opus only.
        let rule = crate::tuning::ModelRule {
            models: names(&["*opus*"]),
            priority: priority(Some(0.5), None),
        };
        let t = zulu(Some(vec![rule]));
        let (choice, _) = pick_a_spent(&t, OPUS, views.clone());
        let choice = choice.unwrap();
        took_key(&choice, "alpha");
        let rows = key_rows(&cfg, &t, OPUS, &choice, &views);
        assert_eq!((rows[2].weight, rows[2].weight_rule), (0.5, Some(0)));
        let (choice, _) = pick_a_spent(&t, FABLE, views.clone());
        let choice = choice.unwrap();
        took_key(&choice, "zulu");
        let rows = key_rows(&cfg, &t, FABLE, &choice, &views);
        assert_eq!((rows[2].weight, rows[2].weight_rule), (2.0, None));
    }

    #[test]
    fn a_weighted_profile_with_a_zero_score_still_lets_a_key_spend() {
        let dir = crate::testutil::TempDir::new("select-key-weighted-zero");
        let cfg = keyed(&dir, &["a"]);
        let t = tuned(
            "a",
            AccountLayer {
                priority: priority(Some(1000.0), None),
                ..AccountLayer::default()
            },
        );
        // The Fable reserve (0.5 × 30) holds all 10 points of general left.
        let usage = reported(vec![profile("a", 0.0, 90.0, Some(70.0))]);
        let (choice, calls) = pick_tuned(&cfg, &t, OPUS, &usage, &[], all_at(&cfg, 10.0), true);
        let choice = choice.unwrap();
        took_key(&choice, "team");
        assert_eq!(calls, 1);
        let a = &choice.scored[0];
        assert_eq!((a.score, a.weight, a.tier()), (0.0, 1000.0, Some(2)));
    }

    #[test]
    fn unscored_profiles_carry_their_resolved_weight() {
        let sel = SelectionConfig::default();
        let t = tuned(
            "missing",
            AccountLayer {
                priority: priority(Some(3.0), None),
                by_model: Some(vec![crate::tuning::ModelRule {
                    models: names(&["*fable*"]),
                    priority: priority(Some(0.25), None),
                }]),
                ..AccountLayer::default()
            },
        );
        let r = report(vec![profile("gone", 99.5, 40.0, None)]);
        let all = names(&["missing", "gone"]);
        let scored = score_all(&sel, &t, &all, &r, OPUS, now());
        assert_eq!(scored[0].out, Some(Out::NoSnapshot));
        assert_eq!(scored[0].weight, 3.0);
        assert!(scored[0].notes.is_empty());
        assert_eq!(scored[1].out, Some(Out::FiveHourFloor));
        assert_eq!(scored[1].weight, 1.0);
        let scored = score_all(&sel, &t, &all, &r, FABLE, now());
        assert_eq!(scored[0].weight, 0.25);
    }

    /// A config whose token dir holds credentials for `profiles`.
    fn claude_config(dir: &std::path::Path, profiles: &[&str]) -> ClaudeConfig {
        ClaudeConfig {
            auth: ClaudeAuth::Token,
            profiles: names(profiles),
            token_dir: dir.display().to_string(),
            ..ClaudeConfig::default()
        }
    }

    fn empty_env() -> std::collections::BTreeMap<String, String> {
        std::collections::BTreeMap::new()
    }

    fn no_accounts() -> Accounts {
        Accounts::default()
    }

    /// `choose` with no API key configured.
    fn choose_nk(
        claude: &ClaudeConfig,
        env: &dyn EnvSource,
        model: &str,
        now: Timestamp,
        usage: &UsageSource,
        exclude: &[String],
    ) -> Result<Choice> {
        choose(
            claude,
            &tun(),
            env,
            model,
            now,
            usage,
            exclude,
            Keys { eligible: true },
            &no_accounts,
        )
    }

    #[test]
    fn choose_scores_the_credentialed_profiles_and_warns_about_the_rest() {
        let dir = crate::testutil::TempDir::new("select-choose");
        dir.write_file("team03.token", "t\n", 0o600);
        dir.write_file("personal.token", "t\n", 0o600);
        let cfg = claude_config(dir.path(), &["team03", "team04", "personal"]);

        let choice = choose_nk(
            &cfg,
            &empty_env(),
            "claude-opus-5[1M]",
            now(),
            &UsageSource::Report(live()),
            &[],
        )
        .unwrap();

        assert_eq!(choice.account.profile, "personal");
        assert_eq!(choice.scored.len(), 2, "team04 is not scored");
        assert!(choice.degraded.is_none());
        assert_eq!(choice.warnings.len(), 1);
        assert!(
            choice.warnings[0].contains("team04"),
            "{:?}",
            choice.warnings
        );
        assert_eq!(choice.tier_note(), None);
    }

    #[test]
    fn a_tier_two_winner_says_so_without_the_reserve_note() {
        let dir = crate::testutil::TempDir::new("select-tier-note");
        dir.write_file("ramp.token", "t\n", 0o600);
        dir.write_file("spent.token", "t\n", 0o600);
        let cfg = claude_config(dir.path(), &["ramp", "spent"]);

        let r = report(vec![
            profile("ramp", 92.0, 40.0, None),
            profile("spent", 0.0, 100.0, None),
        ]);
        let pick = |cfg: &ClaudeConfig, r: &UsageReport| {
            let read = read_of(BTreeMap::new(), &[("spent", &[limits::GENERAL])]);
            pick_read(
                cfg,
                &tun(),
                OPUS,
                &UsageSource::Report(r.clone()),
                &[],
                read,
                true,
            )
            .0
            .unwrap()
        };
        let choice = pick(&cfg, &r);
        assert_eq!(choice.account.profile, "ramp");
        assert_eq!(
            choice.tier_note().as_deref(),
            Some("ramp chosen from tier 2: in the 5-hour ramp")
        );

        // The default reserve zeroes both; the re-score leaves ramp in tier 2.
        let r = report(vec![
            profile("ramp", 92.0, 80.0, Some(10.0)),
            profile("spent", 0.0, 100.0, Some(10.0)),
        ]);
        let choice = pick(&cfg, &r);
        assert_eq!(choice.account.profile, "ramp");
        assert_eq!(
            choice.scored[0].note().as_deref(),
            Some(
                "scored without the Fable reserve (it zeroed every candidate); \
                 in the 5-hour ramp"
            )
        );
        assert_eq!(
            choice.tier_note().as_deref(),
            Some("ramp chosen from tier 2: in the 5-hour ramp")
        );

        // The same re-score puts an account outside its ramp in tier 1.
        dir.write_file("idle.token", "t\n", 0o600);
        let idle_cfg = claude_config(dir.path(), &["idle", "spent"]);
        let r = report(vec![
            profile("idle", 0.0, 80.0, Some(10.0)),
            profile("spent", 0.0, 100.0, Some(10.0)),
        ]);
        let choice = pick(&idle_cfg, &r);
        assert_eq!(choice.account.profile, "idle");
        assert_eq!(
            choice.scored[0].note().as_deref(),
            Some("scored without the Fable reserve (it zeroed every candidate)")
        );
        assert_eq!(choice.tier_note(), None);

        // No usable candidate: preference order, no tier.
        let choice = pick(
            &cfg,
            &report(vec![
                profile("ramp", 100.0, 40.0, None),
                profile("spent", 100.0, 40.0, None),
            ]),
        );
        assert!(choice.degraded.is_some());
        assert_eq!(choice.tier_note(), None);
    }

    #[test]
    fn choose_falls_back_to_preference_order_whenever_the_data_cannot_decide() {
        let dir = crate::testutil::TempDir::new("select-degraded");
        dir.write_file("team03.token", "t\n", 0o600);
        dir.write_file("team04.token", "t\n", 0o600);
        let cfg = claude_config(dir.path(), &["team03", "team04"]);

        let unreachable = UsageSource::Unavailable("connection refused".into());
        let choice = choose_nk(&cfg, &empty_env(), "m", now(), &unreachable, &[]).unwrap();
        assert_eq!(choice.account.profile, "team03");
        assert!(choice.degraded.unwrap().contains("connection refused"));

        let offline = UsageSource::Report(UsageReport {
            daemon_status: Some("offline".into()),
            ..live()
        });
        let choice = choose_nk(&cfg, &empty_env(), "m", now(), &offline, &[]).unwrap();
        assert_eq!(choice.account.profile, "team03");
        assert!(choice.degraded.unwrap().contains("offline"));
        assert!(choice.scored.iter().all(|s| !s.usable));

        // Data that is present but unusable for every candidate.
        let all_bad = UsageSource::Report(report(vec![
            ProfileUsage {
                auth: AuthState::Rejected,
                ..profile("team03", 0.0, 0.0, None)
            },
            profile("team04", 99.9, 0.0, None),
        ]));
        let choice = choose_nk(&cfg, &empty_env(), "m", now(), &all_bad, &[]).unwrap();
        assert_eq!(choice.account.profile, "team03");
        let degraded = choice.degraded.unwrap();
        assert!(degraded.contains("auth is rejected"), "{degraded}");
        assert!(degraded.contains("5-hour"), "{degraded}");
    }

    #[test]
    fn choose_fails_when_nothing_has_a_credential() {
        let dir = crate::testutil::TempDir::new("select-nocreds");
        let cfg = claude_config(dir.path(), &["team03", "team04"]);
        let err = choose_nk(
            &cfg,
            &empty_env(),
            "m",
            now(),
            &UsageSource::Report(live()),
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("no configured Claude profile"), "{err}");
        assert!(err.contains("team03.token"), "{err}");

        // With every profile set aside there is no credential to look for.
        dir.write_file("team03.token", "t\n", 0o600);
        let only = claude_config(dir.path(), &["team03"]);
        let err = choose_nk(
            &only,
            &empty_env(),
            "m",
            now(),
            &UsageSource::Report(live()),
            &["team03".to_string()],
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "no configured Claude profile is left once team03 is set aside"
        );
    }

    #[test]
    fn choose_skips_excluded_profiles_and_errors_only_when_none_remains() {
        let dir = crate::testutil::TempDir::new("select-exclude");
        dir.write_file("team03.token", "t\n", 0o600);
        dir.write_file("personal.token", "t\n", 0o600);
        let cfg = claude_config(dir.path(), &["team03", "team04", "personal"]);
        let pick = |exclude: &[String]| {
            choose_nk(
                &cfg,
                &empty_env(),
                "claude-opus-5[1M]",
                now(),
                &UsageSource::Report(live()),
                exclude,
            )
        };

        let choice = pick(&["personal".to_string()]).unwrap();
        assert_eq!(choice.account.profile, "team03");
        assert!(choice.scored.iter().all(|s| s.profile != "personal"));
        assert!(choice.warnings.iter().all(|w| !w.contains("personal")));

        // team04 has no credential, so excluding both others leaves nothing.
        assert!(pick(&["personal".to_string(), "team03".to_string()]).is_err());
    }

    const OPUS: &str = "claude-opus-5[1M]";
    const FABLE: &str = "claude-fable-5-1[1m]";

    /// A token-auth config over `dir` with `profiles` credentialed and one
    /// key, `team`, whose 0600 key file exists and whose models are `*`.
    fn keyed(dir: &crate::testutil::TempDir, profiles: &[&str]) -> ClaudeConfig {
        for p in profiles {
            dir.write_file(&format!("{p}.token"), "t\n", 0o600);
        }
        let mut cfg = claude_config(dir.path(), profiles);
        add_key(dir, &mut cfg, "team", &["*"]);
        cfg
    }

    fn add_key(
        dir: &crate::testutil::TempDir,
        cfg: &mut ClaudeConfig,
        name: &str,
        models: &[&str],
    ) {
        let path = dir.write_file(&format!("{name}.key"), "sk-ant-api\n", 0o600);
        let mut key = ApiKeyConfig::new(&path.display().to_string(), 420.0, models);
        key.reserve_usd = 20.0;
        cfg.api_keys.insert(name.to_string(), key);
    }

    fn budget_view(spent: f64) -> BudgetView {
        BudgetView {
            month: "2026-09".to_string(),
            spent_usd: spent,
            local_usd: spent,
            budget_usd: 420.0,
            reserve_usd: 20.0,
            turns: 3,
            unmeasured_turns: 0,
            exhausted: None,
            remote: true,
            broker_unreadable: false,
            month_end: "2026-10-01T00:00:00Z".parse().unwrap(),
            pace_end: "2026-10-01T00:00:00Z".parse().unwrap(),
            pace_usd: 400.0,
            corrections: Vec::new(),
            ledger_error: None,
            ignored: Vec::new(),
        }
    }

    /// `choose` with the default tuning, keys `eligible`, the given budget
    /// views and no flags, and how often the account read ran.
    fn pick_with(
        cfg: &ClaudeConfig,
        model: &str,
        usage: &UsageSource,
        exclude: &[&str],
        views: BTreeMap<String, BudgetView>,
        eligible: bool,
    ) -> (Result<Choice>, usize) {
        let read = Accounts {
            keys: views,
            flags: BTreeMap::new(),
        };
        pick_read(cfg, &tun(), model, usage, exclude, read, eligible)
    }

    fn pick_tuned(
        cfg: &ClaudeConfig,
        tuning: &Tuning,
        model: &str,
        usage: &UsageSource,
        exclude: &[&str],
        views: BTreeMap<String, BudgetView>,
        eligible: bool,
    ) -> (Result<Choice>, usize) {
        let read = Accounts {
            keys: views,
            flags: BTreeMap::new(),
        };
        pick_read(cfg, tuning, model, usage, exclude, read, eligible)
    }

    fn pick_read(
        cfg: &ClaudeConfig,
        tuning: &Tuning,
        model: &str,
        usage: &UsageSource,
        exclude: &[&str],
        read: Accounts,
        eligible: bool,
    ) -> (Result<Choice>, usize) {
        let calls = std::cell::Cell::new(0);
        let accounts = || {
            calls.set(calls.get() + 1);
            read.clone()
        };
        let choice = choose(
            cfg,
            tuning,
            &empty_env(),
            model,
            now(),
            usage,
            &names(exclude),
            Keys { eligible },
            &accounts,
        );
        (choice, calls.get())
    }

    fn all_at(cfg: &ClaudeConfig, spent: f64) -> BTreeMap<String, BudgetView> {
        cfg.api_keys
            .keys()
            .map(|k| (k.clone(), budget_view(spent)))
            .collect()
    }

    fn pick(
        cfg: &ClaudeConfig,
        model: &str,
        usage: UsageSource,
        exclude: &[&str],
    ) -> (Result<Choice>, usize) {
        pick_with(cfg, model, &usage, exclude, all_at(cfg, 10.0), true)
    }

    fn reported(profiles: Vec<ProfileUsage>) -> UsageSource {
        UsageSource::Report(report(profiles))
    }

    /// A profile whose general window reads 100 % and whose Fable window
    /// reads 0 %. The reading alone leaves it 0.1 points, which the Fable
    /// reserve holds from non-Fable work; a test whose premise is a spent
    /// bucket flags it too, through [`spent_read`] or [`pick_spent`].
    fn spent(name: &str) -> ProfileUsage {
        profile(name, 0.0, 100.0, Some(0.0))
    }

    /// An account read with `views` and a `general` flag on each of `spent`.
    fn spent_read(views: BTreeMap<String, BudgetView>, spent: &[&str]) -> Accounts {
        let flags: Vec<(&str, &[&str])> =
            spent.iter().map(|p| (*p, &[limits::GENERAL][..])).collect();
        read_of(views, &flags)
    }

    /// [`pick`] with each of `spent` flagged `general`.
    fn pick_spent(
        cfg: &ClaudeConfig,
        model: &str,
        usage: UsageSource,
        exclude: &[&str],
        spent: &[&str],
    ) -> (Result<Choice>, usize) {
        let read = spent_read(all_at(cfg, 10.0), spent);
        pick_read(cfg, &tun(), model, &usage, exclude, read, true)
    }

    fn fresh(name: &str) -> ProfileUsage {
        profile(name, 0.0, 10.0, Some(10.0))
    }

    fn took_key(choice: &Choice, name: &str) {
        assert_eq!(choice.account.profile, name, "{choice:?}");
        assert_eq!(choice.account.auth, ClaudeAuth::ApiKey);
        assert!(choice.degraded.is_none());
    }

    #[test]
    fn a_profile_with_a_positive_score_wins_on_one_account_read() {
        let dir = crate::testutil::TempDir::new("select-key-profile-wins");
        let cfg = keyed(&dir, &["a", "b"]);
        let (choice, calls) = pick(&cfg, OPUS, reported(vec![spent("a"), fresh("b")]), &[]);
        let choice = choice.unwrap();
        assert_eq!(choice.account.profile, "b");
        assert_eq!(choice.keys, KeyDecision::ProfileWon);
        assert!(choice.key_notes.is_empty());
        // The read is made for the profiles' flags whatever the keys need.
        assert_eq!(calls, 1);
    }

    #[test]
    fn every_profile_out_of_quota_overflows_to_the_key_with_a_note() {
        let dir = crate::testutil::TempDir::new("select-key-overflow");
        let cfg = keyed(&dir, &["a", "b", "nocred"]);
        std::fs::remove_file(dir.path().join("nocred.token")).unwrap();
        let usage = || reported(vec![spent("a"), spent("b"), fresh("nocred")]);

        // Every credentialed profile flagged; a credential-less one is no
        // statement either way.
        let (choice, calls) = pick_spent(&cfg, OPUS, usage(), &[], &["a", "b"]);
        let choice = choice.unwrap();
        took_key(&choice, "team");
        assert_eq!(calls, 1);
        let out = format!(
            "general exhausted until {} (flagged {})",
            now() + SignedDuration::from_hours(24),
            now() - SignedDuration::from_hours(1)
        );
        assert_eq!(
            choice.key_notes,
            vec![format!(
                "no profile can take {OPUS} (a: {out}; b: {out}); \
                 using API key team: $10.00 of $420.00 spent this month"
            )]
        );

        // One excluded, the other flagged.
        let (choice, _) = pick_spent(&cfg, OPUS, usage(), &["a"], &["b"]);
        took_key(&choice.unwrap(), "team");

        // The only profile excluded: no usage report is needed.
        let one = keyed(&dir, &["a"]);
        for usage in [
            UsageSource::Unavailable("connection refused".into()),
            reported(vec![fresh("a")]),
        ] {
            let (choice, calls) = pick(&one, OPUS, usage, &["a"]);
            let choice = choice.unwrap();
            took_key(&choice, "team");
            assert_eq!(calls, 1);
            assert!(choice.key_notes[0].contains("(a: set aside)"), "{choice:?}");
        }

        // A spend read from this host alone says so.
        let mut local = all_at(&cfg, 10.0);
        local.get_mut("team").unwrap().remote = false;
        let read = spent_read(local, &["a", "b"]);
        let (choice, _) = pick_read(&cfg, &tun(), OPUS, &usage(), &[], read, true);
        assert!(choice.unwrap().key_notes[0].ends_with("(spend: this host only)"));

        // A model that does not draw on a missing Fable window ignores it.
        let usage = reported(vec![spent("a"), profile("b", 0.0, 100.0, None)]);
        let (choice, _) = pick_spent(&cfg, OPUS, usage, &[], &["a", "b"]);
        took_key(&choice.unwrap(), "team");
    }

    #[test]
    fn any_profile_that_cannot_take_the_work_lets_the_key_take_it() {
        let dir = crate::testutil::TempDir::new("select-key-cannot");
        let cfg = keyed(&dir, &["a", "b"]);
        let b = fresh("b");
        let cases: Vec<(Option<ProfileUsage>, &str, Out)> = vec![
            (
                Some(ProfileUsage {
                    stale_reason: Some("rate limited".into()),
                    ..b.clone()
                }),
                FABLE,
                Out::CarriedForward,
            ),
            (
                Some(ProfileUsage {
                    updated_at: now().checked_sub(SignedDuration::from_hours(2)).unwrap(),
                    ..b.clone()
                }),
                FABLE,
                Out::Stale,
            ),
            (
                Some(ProfileUsage {
                    auth: AuthState::Rejected,
                    ..b.clone()
                }),
                FABLE,
                Out::Auth,
            ),
            (None, FABLE, Out::NoSnapshot),
            (
                Some(ProfileUsage {
                    windows: vec![window(FIVE_HOUR, 0.0, 3), window("7-day_fable", 10.0, 100)],
                    ..b.clone()
                }),
                OPUS,
                Out::NoGeneralWindow,
            ),
            (
                Some(profile("b", 0.0, 10.0, None)),
                FABLE,
                Out::NoFableWindow,
            ),
            (
                Some(profile("b", 99.5, 10.0, Some(10.0))),
                FABLE,
                Out::FiveHourFloor,
            ),
        ];
        for (b, model, out) in cases {
            let mut profiles = vec![spent("a")];
            profiles.extend(b.clone());
            let (choice, calls) = pick_spent(&cfg, model, reported(profiles), &[], &["a"]);
            let choice = choice.unwrap();
            took_key(&choice, "team");
            assert_eq!(calls, 1, "{out:?}");
            let scored_b = choice.scored.iter().find(|s| s.profile == "b").unwrap();
            assert_eq!(scored_b.out, Some(out));
            assert!(
                choice.key_notes[0]
                    .contains(&format!("b: {}", scored_b.reason.as_deref().unwrap())),
                "{choice:?}"
            );
        }

        // Every profile unusable, none of them zero-scored: still the key.
        for each in [
            |n: &str| ProfileUsage {
                stale_reason: Some("x".into()),
                ..fresh(n)
            },
            |n: &str| profile(n, 99.5, 10.0, Some(10.0)),
        ] {
            let (choice, calls) = pick(&cfg, OPUS, reported(vec![each("a"), each("b")]), &[]);
            took_key(&choice.unwrap(), "team");
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn usage_data_unavailable_keeps_preference_order_and_no_key() {
        let dir = crate::testutil::TempDir::new("select-key-nodata");
        let cfg = keyed(&dir, &["a", "b"]);
        let offline = UsageSource::Report(UsageReport {
            daemon_status: Some("offline".into()),
            ..report(vec![fresh("a"), fresh("b")])
        });
        for usage in [UsageSource::Unavailable("refused".into()), offline] {
            let (choice, calls) = pick(&cfg, OPUS, usage, &[]);
            let choice = choice.unwrap();
            assert_eq!(calls, 1);
            assert!(choice.scored.iter().all(|s| s.out == Some(Out::NoData)));
            assert_eq!(choice.account.profile, "a");
            assert_eq!(choice.keys, KeyDecision::UsageUnknown);
            assert!(choice.degraded.is_some());
        }
    }

    #[test]
    fn out_is_set_exactly_where_reason_is() {
        let r = report(vec![
            spent("a"),
            fresh("b"),
            profile("c", 99.5, 10.0, Some(10.0)),
            profile("d", 0.0, 10.0, None),
        ]);
        let sel = SelectionConfig::default();
        for model in [OPUS, FABLE] {
            for s in score_all(
                &sel,
                &tun(),
                &names(&["a", "b", "c", "d", "e"]),
                &r,
                model,
                now(),
            ) {
                assert_eq!(s.reason.is_some(), s.out.is_some(), "{s:?}");
            }
        }
    }

    #[test]
    fn a_setup_with_no_credential_goes_to_the_key() {
        let dir = crate::testutil::TempDir::new("select-key-nocred");
        let mut cfg = claude_config(dir.path(), &["a", "b"]);
        add_key(&dir, &mut cfg, "team", &["*"]);
        let (choice, calls) = pick(&cfg, OPUS, reported(vec![spent("a"), spent("b")]), &[]);
        took_key(&choice.unwrap(), "team");
        assert_eq!(calls, 1);

        // One credential-less beside one zero-scored: the key.
        dir.write_file("a.token", "t\n", 0o600);
        let (choice, _) = pick(&cfg, OPUS, reported(vec![spent("a"), spent("b")]), &[]);
        took_key(&choice.unwrap(), "team");
    }

    #[test]
    fn a_key_is_passed_over_for_its_own_reasons_and_todays_result_stands() {
        let dir = crate::testutil::TempDir::new("select-key-gates");
        let base = keyed(&dir, &["a"]);
        let usage = || reported(vec![spent("a")]);
        let flagged = || {
            let mut v = budget_view(10.0);
            v.exhausted = Some(claude_usage_mqtt_core::Exhausted::new(
                now(),
                Some("inv".into()),
                Some("credit balance is too low".into()),
            ));
            BTreeMap::from([("team".to_string(), v)])
        };
        let unreadable = || {
            let mut v = budget_view(0.0);
            v.ledger_error = Some("budget ledger /l/team.json is damaged".into());
            BTreeMap::from([("team".to_string(), v)])
        };
        let mut fable_only = base.clone();
        fable_only.api_keys.get_mut("team").unwrap().models = names(&["*fable*"]);
        let mut no_file = base.clone();
        no_file.api_keys.get_mut("team").unwrap().key_file =
            dir.path().join("gone.key").display().to_string();
        let gone = dir.path().join("gone.key").display().to_string();
        let cases: Vec<(&ClaudeConfig, BTreeMap<String, BudgetView>, String)> = vec![
            (
                &fable_only,
                all_at(&base, 0.0),
                "models do not match".into(),
            ),
            (
                &no_file,
                all_at(&base, 0.0),
                format!("no key file at {gone}"),
            ),
            (
                &base,
                all_at(&base, 400.0),
                "$400.00 of $420.00 spent, reserve $20.00".into(),
            ),
            (&base, flagged(), format!("exhausted since {}", now())),
            (
                &base,
                unreadable(),
                "ledger unreadable: budget ledger /l/team.json is damaged".into(),
            ),
        ];
        for (cfg, views, why) in cases {
            let (choice, calls) = pick_with(cfg, OPUS, &usage(), &[], views.clone(), true);
            let choice = choice.unwrap();
            assert_eq!(calls, 1, "{why}");
            assert_eq!(choice.account.profile, "a", "{why}");
            assert_eq!(
                choice.key_notes,
                vec![format!("API key team passed over: {why}")]
            );

            // With no profile left, the reasons join the refusal.
            let (choice, _) = pick_with(cfg, OPUS, &usage(), &["a"], views, true);
            let err = choice.unwrap_err().to_string();
            assert_eq!(
                err,
                format!(
                    "no configured Claude profile is left once a is set aside; \
                     API key team passed over: {why}"
                )
            );
        }

        // Not eligible (a launch), or the key itself set aside: no key.
        let (choice, calls) = pick_with(&base, OPUS, &usage(), &[], all_at(&base, 0.0), false);
        let choice = choice.unwrap();
        assert_eq!((choice.account.profile.as_str(), calls), ("a", 1));
        assert_eq!(choice.keys, KeyDecision::Ineligible);
        assert!(choice.key_notes.is_empty());
        let (choice, calls) = pick(&base, OPUS, usage(), &["team"]);
        assert_eq!((choice.unwrap().account.profile.as_str(), calls), ("a", 1));
    }

    #[test]
    fn a_reading_at_100_is_not_spent_until_a_flag_says_so() {
        let dir = crate::testutil::TempDir::new("select-reading-cap");
        let cfg = keyed(&dir, &["a"]);
        let pick = |model: &str, a: ProfileUsage, flags: &[(&str, &[&str])]| {
            let read = read_of(all_at(&cfg, 10.0), flags);
            pick_read(&cfg, &tun(), model, &reported(vec![a]), &[], read, true)
                .0
                .unwrap()
        };

        // Unflagged, a general window read at 100 % counts 0.1 points left
        // over its 100 hours, and the profile wins over the key.
        let c = pick(OPUS, profile("a", 0.0, 100.0, None), &[]);
        assert_eq!(c.account.profile, "a");
        assert_eq!(c.stage, Some(Stage::Quota));
        let a = row(&c, "a");
        assert!(a.usable);
        assert_eq!(a.general.unwrap().util, READING_CEILING_PCT);
        assert!(
            (a.score - (100.0 - READING_CEILING_PCT) / 100.0).abs() < 1e-12,
            "{a:?}"
        );

        // Above 99.9 counts as 99.9 too.
        let c = pick(OPUS, profile("a", 0.0, 100.5, None), &[]);
        assert_eq!(c.account.profile, "a");
        assert_eq!(row(&c, "a").general.unwrap().util, READING_CEILING_PCT);

        // A `general` flag takes it out, and the key takes the turn.
        let c = pick(
            OPUS,
            profile("a", 0.0, 100.0, None),
            &[("a", &[limits::GENERAL])],
        );
        took_key(&c, "team");
        let a = row(&c, "a");
        assert!(!a.usable);
        assert_eq!(a.out, Some(Out::WeeklyExhausted));
        assert!(a
            .reason
            .as_deref()
            .unwrap()
            .starts_with("general exhausted until"));

        // A Fable bucket read at 100 % scores a Fable turn at its 0.1 left.
        let c = pick(FABLE, profile("a", 0.0, 10.0, Some(100.0)), &[]);
        assert_eq!(c.account.profile, "a");
        let a = row(&c, "a");
        assert_eq!(a.fable.unwrap().util, READING_CEILING_PCT);
        assert!(
            (a.score - (100.0 - READING_CEILING_PCT) / 100.0).abs() < 1e-12,
            "{a:?}"
        );
    }

    #[test]
    fn spent_weekly_names_the_bucket_a_reading_at_the_cap_shows_spent() {
        let sel = SelectionConfig::default();
        // General at `g` resetting in 100 h, Fable at `f` resetting in 50 h.
        let usage = |g: f64, f: f64| ProfileUsage {
            windows: vec![
                window(FIVE_HOUR, 100.0, 3),
                window("seven_day", g, 100),
                window("7-day_fable", f, 50),
            ],
            ..profile("a", 0.0, g, None)
        };
        let spent = |u: &ProfileUsage, bucket: &str| spent_weekly(&sel, u, bucket, now());
        let general = Ok(Some((limits::GENERAL, at(100).unwrap())));
        let fable = Ok(Some((limits::FABLE, at(50).unwrap())));

        assert_eq!(spent(&usage(100.0, 0.0), limits::GENERAL), general);
        assert_eq!(spent(&usage(99.9, 0.0), limits::GENERAL), general);
        assert_eq!(spent(&usage(99.8, 0.0), limits::GENERAL), Ok(None));

        // A window with no reset, or one already past, gives no `until`.
        for resets_at in [None, at(-1)] {
            let mut u = usage(100.0, 0.0);
            u.windows[1].resets_at = resets_at;
            assert_eq!(spent(&u, limits::GENERAL), Ok(None), "{resets_at:?}");
        }

        // A Fable refusal: the Fable window first, then the general one.
        assert_eq!(spent(&usage(10.0, 100.0), limits::FABLE), fable);
        assert_eq!(spent(&usage(100.0, 50.0), limits::FABLE), general);
        assert_eq!(spent(&usage(99.0, 99.0), limits::FABLE), Ok(None));
        // A general refusal does not look at the Fable window.
        assert_eq!(spent(&usage(10.0, 100.0), limits::GENERAL), Ok(None));

        // A 5-hour refusal never flags from a reading.
        assert_eq!(spent(&usage(100.0, 100.0), limits::FIVE_HOUR), Ok(None));

        // A reading that selection would not score gives selection's reason.
        let carried = ProfileUsage {
            stale_reason: Some("rate limited".into()),
            ..usage(100.0, 0.0)
        };
        assert_eq!(
            spent(&carried, limits::GENERAL),
            Err("the reading is carried forward (rate limited)".to_string())
        );
    }

    #[test]
    fn keys_are_tried_in_name_order_on_one_budget_read() {
        let dir = crate::testutil::TempDir::new("select-key-order");
        let mut cfg = keyed(&dir, &["a"]);
        add_key(&dir, &mut cfg, "alpha", &["*"]);
        add_key(&dir, &mut cfg, "zulu", &["*"]);
        let usage = || reported(vec![spent("a")]);
        let (choice, calls) = pick(&cfg, OPUS, usage(), &[]);
        took_key(&choice.unwrap(), "alpha");
        assert_eq!(calls, 1);

        let mut views = all_at(&cfg, 10.0);
        views.get_mut("alpha").unwrap().spent_usd = 410.0;
        let (choice, calls) = pick_with(&cfg, OPUS, &usage(), &[], views.clone(), true);
        let choice = choice.unwrap();
        took_key(&choice, "team");
        assert_eq!(calls, 1);
        let rows = key_rows(&cfg, &tun(), OPUS, &choice, &views);
        let summary: Vec<(&str, bool, Option<&str>)> = rows
            .iter()
            .map(|r| (r.name.as_str(), r.used, r.why_not.as_deref()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    "alpha",
                    false,
                    Some("$410.00 of $420.00 spent, reserve $20.00")
                ),
                ("team", true, None),
                ("zulu", false, Some("key team was taken first")),
            ]
        );

        // The excluded key is skipped and the next one taken.
        let (choice, _) = pick(&cfg, OPUS, usage(), &["alpha"]);
        took_key(&choice.unwrap(), "team");
    }

    /// A flag on `bucket` raised an hour before [`now`], until a day after.
    fn flag(bucket: &str) -> (String, claude_usage_mqtt_core::Exhausted) {
        let mut e = claude_usage_mqtt_core::Exhausted::new(
            now() - SignedDuration::from_hours(1),
            Some("inv".into()),
            Some("You've reached your Fable limit.".into()),
        );
        e.until = Some(now() + SignedDuration::from_hours(24));
        (bucket.to_string(), e)
    }

    /// An account read with `views` and `flags`, by profile.
    fn read_of(views: BTreeMap<String, BudgetView>, flags: &[(&str, &[&str])]) -> Accounts {
        Accounts {
            keys: views,
            flags: flags
                .iter()
                .map(|(p, buckets)| (p.to_string(), buckets.iter().map(|b| flag(b)).collect()))
                .collect(),
        }
    }

    fn pick_flagged(
        cfg: &ClaudeConfig,
        model: &str,
        usage: UsageSource,
        views: BTreeMap<String, BudgetView>,
        flags: &[(&str, &[&str])],
        eligible: bool,
    ) -> (Choice, usize) {
        let read = read_of(views, flags);
        let (choice, calls) = pick_read(cfg, &tun(), model, &usage, &[], read, eligible);
        (choice.unwrap(), calls)
    }

    fn out_of(choice: &Choice, profile: &str) -> Option<Out> {
        choice
            .scored
            .iter()
            .find(|s| s.profile == profile)
            .unwrap()
            .out
    }

    #[test]
    fn a_flag_makes_a_profile_unusable_for_the_models_that_draw_on_its_bucket() {
        let dir = crate::testutil::TempDir::new("select-flag-buckets");
        let mut cfg = claude_config(dir.path(), &["a", "b"]);
        for p in ["a", "b"] {
            dir.write_file(&format!("{p}.token"), "t\n", 0o600);
        }
        cfg.selection.fable_models = names(&["*fable*"]);
        // a would win on its snapshot; b is the fallback.
        let usage = || reported(vec![fresh("a"), profile("b", 0.0, 50.0, Some(50.0))]);
        // A bucket of another name is shown by `ccc budget` and skipped here.
        let cases: [(&str, &str, Option<Out>); 8] = [
            ("seven_day_opus", FABLE, None),
            ("seven_day_opus", OPUS, None),
            (limits::FABLE, FABLE, Some(Out::WeeklyExhausted)),
            (limits::FABLE, OPUS, None),
            (limits::GENERAL, FABLE, Some(Out::WeeklyExhausted)),
            (limits::GENERAL, OPUS, Some(Out::WeeklyExhausted)),
            (limits::FIVE_HOUR, FABLE, Some(Out::FiveHourExhausted)),
            (limits::FIVE_HOUR, OPUS, Some(Out::FiveHourExhausted)),
        ];
        for (bucket, model, out) in cases {
            let (choice, calls) = pick_flagged(
                &cfg,
                model,
                usage(),
                BTreeMap::new(),
                &[("a", &[bucket])],
                true,
            );
            assert_eq!(calls, 1);
            assert_eq!(out_of(&choice, "a"), out, "{bucket} {model}");
            let expected = if out.is_some() { "b" } else { "a" };
            assert_eq!(choice.account.profile, expected, "{bucket} {model}");
            if out.is_some() {
                let a = &choice.scored[0];
                assert!(!a.usable);
                assert_eq!(
                    a.reason.as_deref(),
                    Some(
                        format!(
                            "{bucket} exhausted until {} (flagged {})",
                            now() + SignedDuration::from_hours(24),
                            now() - SignedDuration::from_hours(1)
                        )
                        .as_str()
                    )
                );
            }
        }

        // The flag is checked before the snapshot, and without one.
        let usage = reported(vec![ProfileUsage {
            auth: AuthState::Rejected,
            ..fresh("a")
        }]);
        let (choice, _) = pick_flagged(
            &cfg,
            OPUS,
            usage,
            BTreeMap::new(),
            &[("a", &[limits::GENERAL]), ("b", &[limits::FIVE_HOUR])],
            true,
        );
        assert_eq!(out_of(&choice, "a"), Some(Out::WeeklyExhausted));
        assert_eq!(out_of(&choice, "b"), Some(Out::FiveHourExhausted));

        // A flag with no reset time says so.
        let mut flags = BTreeMap::new();
        let (bucket, mut e) = flag(limits::GENERAL);
        e.until = None;
        flags.insert(bucket, e);
        assert_eq!(
            flag_out(Some(&flags), false).map(|(_, r)| r),
            Some(format!(
                "general exhausted (flagged {})",
                now() - SignedDuration::from_hours(1)
            ))
        );
    }

    #[test]
    fn a_flagged_profile_lets_a_key_take_the_turn_whatever_the_bucket() {
        let dir = crate::testutil::TempDir::new("select-flag-key");
        let cfg = keyed(&dir, &["a"]);
        for bucket in [limits::FIVE_HOUR, limits::GENERAL] {
            let (choice, calls) = pick_flagged(
                &cfg,
                OPUS,
                reported(vec![fresh("a")]),
                all_at(&cfg, 10.0),
                &[("a", &[bucket])],
                true,
            );
            took_key(&choice, "team");
            assert_eq!(calls, 1);
            let reason = choice.scored[0].reason.clone().unwrap();
            assert!(
                choice.key_notes[0].contains(&format!("(a: {reason})")),
                "{choice:?}"
            );
        }
    }

    #[test]
    fn a_turn_at_the_terminal_still_skips_a_flagged_profile() {
        let dir = crate::testutil::TempDir::new("select-flag-terminal");
        let cfg = keyed(&dir, &["a", "b"]);
        let (choice, calls) = pick_flagged(
            &cfg,
            OPUS,
            reported(vec![fresh("a"), fresh("b")]),
            all_at(&cfg, 10.0),
            &[("a", &[limits::GENERAL])],
            false,
        );
        assert_eq!(choice.account.profile, "b");
        assert_eq!(choice.keys, KeyDecision::Ineligible);
        assert_eq!(calls, 1);
    }

    #[test]
    fn without_usage_data_a_flagged_profile_is_skipped_and_no_key_is_considered() {
        let dir = crate::testutil::TempDir::new("select-flag-nodata");
        let cfg = keyed(&dir, &["a", "b"]);
        let unreachable = || UsageSource::Unavailable("refused".into());
        let (choice, calls) = pick_flagged(
            &cfg,
            OPUS,
            unreachable(),
            all_at(&cfg, 10.0),
            &[("a", &[limits::GENERAL])],
            true,
        );
        assert_eq!(calls, 1);
        assert_eq!(choice.account.profile, "b");
        assert_eq!(choice.keys, KeyDecision::UsageUnknown);
        assert_eq!(out_of(&choice, "a"), Some(Out::WeeklyExhausted));
        assert_eq!(out_of(&choice, "b"), Some(Out::NoData));
        assert!(choice.degraded.unwrap().contains("refused"));

        // Every candidate flagged: an in-budget key takes the turn.
        let both: &[(&str, &[&str])] = &[("a", &[limits::GENERAL]), ("b", &[limits::FIVE_HOUR])];
        let (choice, calls) =
            pick_flagged(&cfg, OPUS, unreachable(), all_at(&cfg, 10.0), both, true);
        took_key(&choice, "team");
        assert_eq!(calls, 1);

        // With no key in budget the first candidate does.
        let (choice, _) = pick_flagged(&cfg, OPUS, unreachable(), all_at(&cfg, 400.0), both, true);
        assert_eq!(choice.account.profile, "a");
        assert!(matches!(
            choice.keys,
            KeyDecision::Looked { took: None, .. }
        ));
        assert!(choice.degraded.is_some());
    }

    #[test]
    fn fallback_order_skips_a_flagged_profile_and_takes_the_first_when_all_are() {
        let dir = crate::testutil::TempDir::new("select-flag-fallback");
        let cfg = claude_config(dir.path(), &["a", "b", "c"]);
        for p in ["a", "b", "c"] {
            dir.write_file(&format!("{p}.token"), "t\n", 0o600);
        }
        // Every snapshot unusable: the choice falls back to configured order.
        let floor = || {
            reported(vec![
                profile("a", 99.9, 10.0, None),
                profile("b", 99.9, 10.0, None),
                profile("c", 99.9, 10.0, None),
            ])
        };
        let (choice, _) = pick_flagged(
            &cfg,
            OPUS,
            floor(),
            BTreeMap::new(),
            &[("a", &[limits::GENERAL])],
            true,
        );
        assert_eq!(choice.account.profile, "b");
        assert!(choice
            .degraded
            .unwrap()
            .contains("a: general exhausted until"));

        let all: &[(&str, &[&str])] = &[
            ("a", &[limits::GENERAL]),
            ("b", &[limits::GENERAL]),
            ("c", &[limits::FIVE_HOUR]),
        ];
        let (choice, _) = pick_flagged(&cfg, OPUS, floor(), BTreeMap::new(), all, true);
        assert_eq!(choice.account.profile, "a");
        assert!(choice.degraded.is_some());
    }

    /// A profile whose general remainder is all held for Fable: 20 % left
    /// against a 45-point reserve.
    fn held(name: &str) -> ProfileUsage {
        profile(name, 0.0, 80.0, Some(10.0))
    }

    const DEFAULT: [Stage; 3] = [Stage::Quota, Stage::ApiKey, Stage::FableReserve];
    const LEGACY: [Stage; 3] = [Stage::Quota, Stage::FableReserve, Stage::ApiKey];

    fn with_order(mut cfg: ClaudeConfig, order: [Stage; 3]) -> ClaudeConfig {
        cfg.selection.stage_order = order.to_vec();
        cfg
    }

    fn without_reserve(s: &Scored) -> bool {
        s.notes.iter().any(|n| n == WITHOUT_RESERVE)
    }

    #[test]
    fn every_profile_held_for_fable_takes_the_key_before_the_reserve() {
        let dir = crate::testutil::TempDir::new("select-stage-key");
        let cfg = keyed(&dir, &["a", "b"]);
        let (choice, calls) = pick(&cfg, OPUS, reported(vec![held("a"), held("b")]), &[]);
        let choice = choice.unwrap();
        took_key(&choice, "team");
        assert_eq!(calls, 1);
        assert_eq!(choice.stage, Some(Stage::ApiKey));
        assert_eq!(choice.stage_note(), None);
        // The table is the reserved one: the zeros that sent the turn to the key.
        assert!(choice
            .scored
            .iter()
            .all(|s| s.score == 0.0 && s.held == Some(Hold::Fable)));
        assert!(!choice.scored.iter().any(without_reserve));
        assert_eq!(
            choice.key_notes,
            vec![format!(
                "no profile can take {OPUS} (a: general quota is held for Fable; \
                 b: general quota is held for Fable); \
                 using API key team: $10.00 of $420.00 spent this month"
            )]
        );
    }

    #[test]
    fn with_no_key_to_spend_the_best_profile_spends_the_reserve() {
        let dir = crate::testutil::TempDir::new("select-stage-reserve");
        let cfg = keyed(&dir, &["a", "b"]);
        // b has the more general quota left once the reserve is ignored.
        let usage = || reported(vec![profile("a", 0.0, 90.0, Some(10.0)), held("b")]);
        let check = |choice: &Choice| {
            assert_eq!(choice.account.profile, "b", "{choice:?}");
            assert_eq!(choice.stage, Some(Stage::FableReserve));
            assert!(choice.degraded.is_none());
            assert!(choice.scored.iter().all(without_reserve));
            assert!(choice.scored.iter().all(|s| s.held.is_none()));
            assert_eq!(
                choice.stage_note().as_deref(),
                Some("no profile has general quota beyond the Fable reserve; b spends into it")
            );
        };

        // The key is out of budget: looked at and passed over.
        let (choice, _) = pick_with(&cfg, OPUS, &usage(), &[], all_at(&cfg, 410.0), true);
        let choice = choice.unwrap();
        check(&choice);
        assert!(matches!(
            choice.keys,
            KeyDecision::Looked { took: None, .. }
        ));
        assert_eq!(choice.key_notes.len(), 1);
        assert!(
            choice.key_notes[0].starts_with("API key team passed over: $410.00"),
            "{:?}",
            choice.key_notes
        );

        // Keys not eligible for the turn, and no key configured.
        let (choice, _) = pick_with(&cfg, OPUS, &usage(), &[], all_at(&cfg, 10.0), false);
        let choice = choice.unwrap();
        check(&choice);
        assert_eq!(choice.keys, KeyDecision::Ineligible);
        let bare = claude_config(dir.path(), &["a", "b"]);
        let (choice, _) = pick(&bare, OPUS, usage(), &[]);
        let choice = choice.unwrap();
        check(&choice);
        assert_eq!(choice.keys, KeyDecision::Ineligible);

        // A key whose models match only Fable work leaves the reserve to it.
        let mut fable_key = claude_config(dir.path(), &["a", "b"]);
        add_key(&dir, &mut fable_key, "team", &["*fable*"]);
        let (choice, _) = pick(&fable_key, OPUS, usage(), &[]);
        let choice = choice.unwrap();
        check(&choice);
        assert_eq!(
            choice.key_notes,
            vec!["API key team passed over: models do not match"]
        );
    }

    #[test]
    fn the_legacy_order_spends_the_reserve_before_the_key() {
        let dir = crate::testutil::TempDir::new("select-stage-legacy");
        let cfg = with_order(keyed(&dir, &["a", "b"]), LEGACY);

        let (choice, calls) = pick(&cfg, OPUS, reported(vec![held("a"), held("b")]), &[]);
        let choice = choice.unwrap();
        assert_eq!(choice.account.profile, "a");
        assert_eq!(choice.stage, Some(Stage::FableReserve));
        assert_eq!(choice.keys, KeyDecision::ProfileWon);
        assert!(choice.key_notes.is_empty());
        assert!(choice.scored.iter().all(without_reserve));
        assert_eq!(calls, 1);

        // Only when nothing scores without the reserve either is the key
        // taken, and the table is the unreserved one. Here the interactive
        // reserve holds the 5 points each has left.
        let mut both_held = cfg.clone();
        both_held.selection.interactive_reserve_profiles = names(&["a", "b"]);
        let usage = reported(vec![
            profile("a", 0.0, 95.0, Some(10.0)),
            profile("b", 0.0, 95.0, Some(10.0)),
        ]);
        let (choice, _) = pick(&both_held, OPUS, usage, &[]);
        let choice = choice.unwrap();
        took_key(&choice, "team");
        assert_eq!(choice.stage, Some(Stage::ApiKey));
        assert!(choice.scored.iter().all(without_reserve));
        assert!(
            choice.key_notes[0].contains(&format!(
                "(a: {HELD_FOR_INTERACTIVE}; b: {HELD_FOR_INTERACTIVE})"
            )),
            "{choice:?}"
        );

        // With no key that may be spent the last resort takes the first.
        let (choice, _) = pick_read(
            &cfg,
            &tun(),
            OPUS,
            &reported(vec![spent("a"), spent("b")]),
            &[],
            spent_read(all_at(&cfg, 410.0), &["a", "b"]),
            true,
        );
        let choice = choice.unwrap();
        assert_eq!(choice.account.profile, "a");
        assert_eq!(choice.stage, None);
        assert!(matches!(
            choice.keys,
            KeyDecision::Looked { took: None, .. }
        ));
    }

    #[test]
    fn a_quota_winner_beside_a_held_profile_says_why_the_held_one_is_zero() {
        let dir = crate::testutil::TempDir::new("select-stage-quota");
        for order in [DEFAULT, LEGACY] {
            let cfg = with_order(keyed(&dir, &["a", "b"]), order);
            let (choice, _) = pick(&cfg, OPUS, reported(vec![held("a"), fresh("b")]), &[]);
            let choice = choice.unwrap();
            assert_eq!(choice.account.profile, "b");
            assert_eq!(choice.stage, Some(Stage::Quota));
            assert_eq!(choice.keys, KeyDecision::ProfileWon);
            assert_eq!(choice.scored[0].notes, vec![HELD_FOR_FABLE]);
            assert!(!choice.scored.iter().any(without_reserve));
        }
    }

    #[test]
    fn the_order_makes_no_difference_for_fable_work_or_with_the_reserve_off() {
        let dir = crate::testutil::TempDir::new("select-stage-same");
        let default = keyed(&dir, &["a", "b"]);
        let legacy = with_order(default.clone(), LEGACY);
        let same = |a: &Choice, b: &Choice| {
            assert_eq!(a.account.profile, b.account.profile);
            assert_eq!(a.stage, b.stage);
            assert_eq!(a.keys, b.keys);
            assert_eq!(a.scored, b.scored);
            assert_eq!(a.key_notes, b.key_notes);
        };

        // Fable work: the reserve does not apply, so the key follows quota.
        let fable_spent: &[(&str, &[&str])] = &[("a", &[limits::FABLE])];
        let pick_fable = |cfg: &ClaudeConfig, usage: Vec<ProfileUsage>, flags| {
            let read = read_of(all_at(cfg, 10.0), flags);
            pick_read(cfg, &tun(), FABLE, &reported(usage), &[], read, true).0
        };
        for (usage, flags) in [
            (vec![held("a"), held("b")], &[][..]),
            (
                vec![profile("a", 0.0, 10.0, Some(100.0)), fresh("b")],
                fable_spent,
            ),
            (vec![profile("a", 0.0, 10.0, Some(100.0))], fable_spent),
        ] {
            let d = pick_fable(&default, usage.clone(), flags);
            let l = pick_fable(&legacy, usage, flags);
            same(&d.unwrap(), &l.unwrap());
        }
        let (d, _) = pick(&default, FABLE, reported(vec![held("a"), held("b")]), &[]);
        assert_eq!(d.unwrap().stage, Some(Stage::Quota));
        let d = pick_fable(
            &default,
            vec![profile("a", 0.0, 10.0, Some(100.0))],
            fable_spent,
        );
        assert_eq!(d.unwrap().stage, Some(Stage::ApiKey));

        // The reserve off: nothing is held, the held profiles win on quota.
        let mut off = default.clone();
        off.selection.reserve_general_for_fable = false;
        let off_legacy = with_order(off.clone(), LEGACY);
        let (d, _) = pick(&off, OPUS, reported(vec![held("a"), held("b")]), &[]);
        let (l, _) = pick(&off_legacy, OPUS, reported(vec![held("a"), held("b")]), &[]);
        let (d, l) = (d.unwrap(), l.unwrap());
        same(&d, &l);
        assert_eq!(d.account.profile, "a");
        assert_eq!(d.stage, Some(Stage::Quota));
        assert!(d
            .scored
            .iter()
            .all(|s| s.held.is_none() && !without_reserve(s)));
    }

    #[test]
    fn only_a_profile_the_reserve_alone_zeroed_is_held_for_fable() {
        let sel = SelectionConfig::default();
        let all = names(&["held", "spent", "nofable", "partial"]);
        let r = report(vec![
            held("held"),
            profile("spent", 0.0, 100.0, Some(10.0)),
            profile("nofable", 0.0, 100.0, None),
            profile("partial", 0.0, 40.0, Some(10.0)),
        ]);
        let flags = spent_read(BTreeMap::new(), &["spent", "nofable"]).flags;
        let score = |model| {
            let holds = interactive_holds(&sel, Some(&r), &flags, &all, now());
            let pass = Holds {
                fable: true,
                interactive: true,
            };
            score_flagged(&sel, &tun(), &all, &r, model, now(), &flags, pass, &holds)
        };
        let scored = score(OPUS);
        let held: Vec<bool> = scored.iter().map(|s| s.held == Some(Hold::Fable)).collect();
        assert_eq!(held, [true, false, false, false]);
        assert_eq!(profile_state(&scored[0]), HELD_FOR_FABLE);
        for flagged in &scored[1..3] {
            assert_eq!(flagged.out, Some(Out::WeeklyExhausted), "{flagged:?}");
        }
        // Fable work holds nothing back.
        assert!(score(FABLE).iter().all(|s| s.held.is_none()));
    }

    /// A snapshot with a 5-hour window and a general window `util_g` spent,
    /// resetting in `reset_h` hours; no Fable bucket.
    fn general_at(name: &str, util_g: f64, reset_h: i64) -> ProfileUsage {
        ProfileUsage {
            windows: vec![
                window(FIVE_HOUR, 0.0, 3),
                window("seven_day", util_g, reset_h),
            ],
            ..profile(name, 0.0, util_g, None)
        }
    }

    fn reserving(list: &[&str]) -> SelectionConfig {
        let mut sel = SelectionConfig::default();
        sel.interactive_reserve_profiles = names(list);
        sel
    }

    /// The holds as `(profile, held_pct, hours to real_reset)`, infinite hours
    /// for a hold with no published reset.
    fn held_by(holds: &[ReserveHold]) -> Vec<(String, f64, f64)> {
        holds
            .iter()
            .map(|h| {
                let hours = h.real_reset.map_or(f64::INFINITY, |t| {
                    t.duration_since(now()).as_secs_f64() / 3600.0
                });
                (h.profile.clone(), h.held_pct, hours)
            })
            .collect()
    }

    fn holds_of(
        sel: &SelectionConfig,
        usage: Vec<ProfileUsage>,
        candidates: &[&str],
    ) -> Vec<(String, f64, f64)> {
        let r = report(usage);
        held_by(&interactive_holds(
            sel,
            Some(&r),
            &BTreeMap::new(),
            &names(candidates),
            now(),
        ))
    }

    #[test]
    fn one_listed_account_with_the_reserve_left_holds_all_of_it() {
        let sel = reserving(&["a"]);
        let holds = holds_of(
            &sel,
            vec![general_at("a", 40.0, 100), general_at("b", 0.0, 150)],
            &["a", "b"],
        );
        assert_eq!(holds, [("a".to_string(), 15.0, 100.0)]);
    }

    #[test]
    fn the_farthest_real_reset_holds_and_ties_go_to_list_order() {
        let sel = reserving(&["a", "b"]);
        let holds = holds_of(
            &sel,
            vec![general_at("a", 0.0, 50), general_at("b", 0.0, 120)],
            &["a", "b"],
        );
        assert_eq!(holds, [("b".to_string(), 15.0, 120.0)]);

        let holds = holds_of(
            &sel,
            vec![general_at("b", 0.0, 80), general_at("a", 0.0, 80)],
            &["b", "a"],
        );
        assert_eq!(holds, [("a".to_string(), 15.0, 80.0)]);
    }

    #[test]
    fn a_short_holder_holds_what_it_has_and_the_next_holds_the_rest() {
        let sel = reserving(&["a", "b", "c"]);
        let holds = holds_of(
            &sel,
            vec![
                general_at("a", 95.0, 150),
                general_at("b", 0.0, 100),
                general_at("c", 0.0, 50),
            ],
            &["a", "b", "c"],
        );
        assert_eq!(
            holds,
            [
                ("a".to_string(), 5.0, 150.0),
                ("b".to_string(), 10.0, 100.0)
            ]
        );

        // Every listed account short: the holds sum to what they have.
        let holds = holds_of(
            &sel,
            vec![
                general_at("a", 95.0, 150),
                general_at("b", 96.0, 100),
                general_at("c", 99.0, 50),
            ],
            &["a", "b", "c"],
        );
        let total: f64 = holds.iter().map(|h| h.1).sum();
        assert!((total - 10.0).abs() < 1e-9, "{holds:?}");
    }

    #[test]
    fn only_a_fresh_readable_unflagged_candidate_holds() {
        let sel = reserving(&["x", "b"]);
        let runner_up = || general_at("b", 0.0, 50);
        let not_a_holder = |x: ProfileUsage, candidates: &[&str]| {
            let holds = holds_of(&sel, vec![x, runner_up()], candidates);
            assert_eq!(holds, [("b".to_string(), 15.0, 50.0)]);
        };
        let x = || general_at("x", 0.0, 150);
        not_a_holder(
            ProfileUsage {
                stale_reason: Some("rate limited".into()),
                ..x()
            },
            &["x", "b"],
        );
        not_a_holder(
            ProfileUsage {
                updated_at: now() - SignedDuration::from_hours(2),
                ..x()
            },
            &["x", "b"],
        );
        not_a_holder(
            ProfileUsage {
                auth: AuthState::Stale,
                ..x()
            },
            &["x", "b"],
        );
        not_a_holder(
            ProfileUsage {
                windows: vec![window(FIVE_HOUR, 0.0, 3), window("7-day_fable", 0.0, 150)],
                ..x()
            },
            &["x", "b"],
        );
        // A bucket read at 100 % holds the 0.1 points it counts as left.
        let holds = holds_of(
            &sel,
            vec![general_at("x", 100.0, 150), runner_up()],
            &["x", "b"],
        );
        assert_eq!(holds.len(), 2, "{holds:?}");
        assert_eq!((holds[0].0.as_str(), holds[0].2), ("x", 150.0));
        assert!((holds[0].1 - 0.1).abs() < 1e-9, "{holds:?}");
        assert!((holds[1].1 - 14.9).abs() < 1e-9, "{holds:?}");
        // Excluded or without a credential: not a candidate of the selection.
        not_a_holder(x(), &["b"]);

        // A `general` flag stops it; a `five_hour` or `fable` flag does not.
        let r = report(vec![x(), runner_up()]);
        let candidates = names(&["x", "b"]);
        let flagged = |bucket: &str| {
            let flags = BTreeMap::from([("x".to_string(), ProfileFlags::from([flag(bucket)]))]);
            held_by(&interactive_holds(
                &sel,
                Some(&r),
                &flags,
                &candidates,
                now(),
            ))[0]
                .0
                .clone()
        };
        assert_eq!(flagged(limits::GENERAL), "b");
        assert_eq!(flagged(limits::FIVE_HOUR), "x");
        assert_eq!(flagged(limits::FABLE), "x");

        // A 5-hour window at its floor does not move the reserve.
        let floored = ProfileUsage {
            windows: vec![window(FIVE_HOUR, 99.5, 3), window("seven_day", 0.0, 150)],
            ..x()
        };
        let holds = holds_of(&sel, vec![floored, runner_up()], &["x", "b"]);
        assert_eq!(holds, [("x".to_string(), 15.0, 150.0)]);
    }

    #[test]
    fn a_window_without_a_reset_orders_as_a_full_week_away() {
        let sel = reserving(&["a", "b"]);
        let a = ProfileUsage {
            windows: vec![
                window(FIVE_HOUR, 0.0, 3),
                UsageWindow {
                    resets_at: None,
                    ..window("seven_day", 0.0, 0)
                },
            ],
            ..profile("a", 0.0, 0.0, None)
        };
        let holds = holds_of(&sel, vec![a, general_at("b", 0.0, 160)], &["a", "b"]);
        assert_eq!(holds, [("a".to_string(), 15.0, f64::INFINITY)]);
        let holds = holds_of(
            &sel,
            vec![
                ProfileUsage {
                    windows: vec![UsageWindow {
                        resets_at: None,
                        ..window("seven_day", 0.0, 0)
                    }],
                    ..profile("a", 0.0, 0.0, None)
                },
                general_at("b", 0.0, 170),
            ],
            &["a", "b"],
        );
        assert_eq!(holds[0].0, "b");
    }

    #[test]
    fn with_the_reserve_off_or_no_report_nothing_is_held() {
        let usage = vec![general_at("a", 0.0, 100)];
        assert!(holds_of(&SelectionConfig::default(), usage, &["a"]).is_empty());
        assert!(interactive_holds(
            &reserving(&["a"]),
            None,
            &BTreeMap::new(),
            &names(&["a"]),
            now()
        )
        .is_empty());
    }

    #[test]
    fn a_weekly_reset_override_does_not_move_the_reserve() {
        let dir = crate::testutil::TempDir::new("select-interactive-override");
        let mut cfg = claude_config(dir.path(), &["a", "b"]);
        for p in ["a", "b"] {
            dir.write_file(&format!("{p}.token"), "t\n", 0o600);
        }
        cfg.selection.interactive_reserve_profiles = names(&["a", "b"]);
        let usage = || reported(vec![general_at("a", 0.0, 150), general_at("b", 0.0, 100)]);
        let early = || Some(WeeklyReset::EarlierBy(SignedDuration::from_hours(100)));
        let tunings = [
            tuned(
                "a",
                AccountLayer {
                    priority: priority(None, early()),
                    ..AccountLayer::default()
                },
            ),
            tuned(
                "a",
                AccountLayer {
                    by_model: Some(vec![crate::tuning::ModelRule {
                        models: names(&["*opus*"]),
                        priority: priority(None, early()),
                    }]),
                    ..AccountLayer::default()
                },
            ),
        ];
        for tuning in &tunings {
            let (choice, _) = pick_tuned(&cfg, tuning, OPUS, &usage(), &[], BTreeMap::new(), true);
            let choice = choice.unwrap();
            assert_eq!(
                held_by(choice.holds.as_deref().unwrap()),
                [("a".to_string(), 15.0, 150.0)]
            );
            // The score runs on the moved reset; the hold keeps the published one.
            assert_eq!(choice.scored[0].general.unwrap().resets_at, at(50).unwrap());
        }
    }

    #[test]
    fn the_interactive_hold_comes_off_the_general_remainder() {
        let sel = SelectionConfig::default();
        let close = |a: f64, b: f64| assert!((a - b).abs() < 1e-9, "{a} != {b}");
        // 60 left, 15 held, no Fable bucket: 45 over 100 h.
        let s = score_one(
            &sel,
            &tun(),
            OPUS,
            &profile("a", 0.0, 40.0, None),
            now(),
            true,
            15.0,
        );
        close(s.score, 0.45);
        // Beside the Fable hold (0.5 × 20): 60 − 10 − 15.
        let s = score_one(
            &sel,
            &tun(),
            OPUS,
            &profile("a", 0.0, 40.0, Some(80.0)),
            now(),
            true,
            15.0,
        );
        close(s.score, 0.35);
        // A Fable model: (30 − 15) / 100 h / 0.5 = 0.3 against a Fable rate of 0.9.
        let s = score_one(
            &sel,
            &tun(),
            FABLE,
            &profile("a", 0.0, 70.0, Some(10.0)),
            now(),
            true,
            15.0,
        );
        close(s.score, 0.3);
    }

    #[test]
    fn held_names_the_release_that_would_help_first() {
        let sel = SelectionConfig::default();
        let held = |model: &str, usage: ProfileUsage, hold_i: f64| {
            let s = score_one(&sel, &tun(), model, &usage, now(), true, hold_i);
            assert_eq!(s.score, 0.0, "{s:?}");
            s.held
        };
        // The interactive hold alone covers the remainder, a Fable hold or not.
        assert_eq!(
            held(OPUS, profile("a", 0.0, 90.0, None), 10.0),
            Some(Hold::Interactive)
        );
        assert_eq!(
            held(OPUS, profile("a", 0.0, 90.0, Some(10.0)), 10.0),
            Some(Hold::Interactive)
        );
        assert_eq!(
            held(FABLE, profile("a", 0.0, 90.0, Some(10.0)), 10.0),
            Some(Hold::Interactive)
        );
        // 40 left above a 10-point hold, all of it under the 45-point Fable hold.
        assert_eq!(
            held(OPUS, profile("a", 0.0, 60.0, Some(10.0)), 10.0),
            Some(Hold::Fable)
        );
        // A general bucket read at 100 %, or a Fable model with its Fable
        // bucket read at 100 %: either still counts 0.1 points left, so
        // releasing the hold helps.
        assert_eq!(
            held(OPUS, profile("a", 0.0, 100.0, Some(10.0)), 10.0),
            Some(Hold::Interactive)
        );
        assert_eq!(
            held(FABLE, profile("a", 0.0, 90.0, Some(100.0)), 10.0),
            Some(Hold::Interactive)
        );

        let s = score_one(
            &sel,
            &tun(),
            OPUS,
            &profile("a", 0.0, 90.0, None),
            now(),
            true,
            10.0,
        );
        assert_eq!(profile_state(&s), HELD_FOR_INTERACTIVE);
        assert_eq!(s.tier_two_reason(), Some(HELD_FOR_INTERACTIVE));
    }

    #[test]
    fn at_a_zero_ratio_fable_work_still_keeps_off_the_held_part() {
        let mut sel = SelectionConfig::default();
        sel.fable_general_ratio = 0.0;
        // The whole remainder held, Fable quota left: barred.
        let s = score_one(
            &sel,
            &tun(),
            FABLE,
            &profile("h", 0.0, 90.0, Some(50.0)),
            now(),
            true,
            10.0,
        );
        assert!(s.usable);
        assert_eq!(s.score, 0.0);
        assert_eq!(s.held, Some(Hold::Interactive));
        // General quota above the hold: the Fable rate alone.
        let s = score_one(
            &sel,
            &tun(),
            FABLE,
            &profile("h", 0.0, 50.0, Some(50.0)),
            now(),
            true,
            15.0,
        );
        assert!((s.score - 0.5).abs() < 1e-9, "{s:?}");
        // The hold released, and a non-holder with a general bucket read at
        // 100 %: as without the reserve.
        for util_g in [90.0, 100.0] {
            let s = score_one(
                &sel,
                &tun(),
                FABLE,
                &profile("h", 0.0, util_g, Some(50.0)),
                now(),
                true,
                0.0,
            );
            assert!((s.score - 0.5).abs() < 1e-9, "{s:?}");
            assert_eq!(s.held, None);
        }
    }

    /// `keyed` with `h` listed for the interactive reserve.
    fn reserved(dir: &crate::testutil::TempDir, profiles: &[&str]) -> ClaudeConfig {
        let mut cfg = keyed(dir, profiles);
        cfg.selection.interactive_reserve_profiles = names(&["h"]);
        cfg
    }

    /// A holder with 10 points left, all held, and no Fable bucket.
    fn holder() -> ProfileUsage {
        profile("h", 0.0, 90.0, None)
    }

    fn without_interactive(s: &Scored) -> bool {
        s.notes.iter().any(|n| n == WITHOUT_INTERACTIVE)
    }

    const INTERACTIVE_NOTE: &str =
        "no profile has general quota beyond the interactive reserve; h spends into it";

    #[test]
    fn a_key_in_budget_is_taken_before_the_interactive_reserve() {
        let dir = crate::testutil::TempDir::new("select-interactive-key");
        let cfg = reserved(&dir, &["a", "h"]);
        let usage = reported(vec![spent("a"), holder()]);
        let (choice, _) = pick_spent(&cfg, OPUS, usage, &[], &["a"]);
        let choice = choice.unwrap();
        took_key(&choice, "team");
        assert_eq!(choice.stage, Some(Stage::ApiKey));
        assert_eq!(
            held_by(choice.holds.as_deref().unwrap()),
            [("h".to_string(), 10.0, 100.0)]
        );
        assert!(
            choice.key_notes[0].contains(&format!(
                "(a: general exhausted until {}",
                now() + SignedDuration::from_hours(24)
            )),
            "{:?}",
            choice.key_notes
        );
        assert!(
            choice.key_notes[0].contains("; h: general quota is held for interactive sessions)"),
            "{:?}",
            choice.key_notes
        );
    }

    #[test]
    fn with_no_key_to_spend_the_holder_spends_the_interactive_reserve() {
        let dir = crate::testutil::TempDir::new("select-interactive-stage");
        let cfg = reserved(&dir, &["a", "h"]);
        let usage = || reported(vec![spent("a"), holder()]);
        let check = |choice: &Choice| {
            assert_eq!(choice.account.profile, "h", "{choice:?}");
            assert_eq!(choice.stage, Some(Stage::InteractiveReserve));
            assert!(choice.degraded.is_none());
            assert!(choice
                .scored
                .iter()
                .filter(|s| s.usable)
                .all(without_interactive));
            assert!(choice.scored.iter().all(|s| s.held.is_none()));
            assert_eq!(choice.stage_note().as_deref(), Some(INTERACTIVE_NOTE));
        };

        let read = |views| spent_read(views, &["a"]);
        let (choice, _) = pick_read(
            &cfg,
            &tun(),
            OPUS,
            &usage(),
            &[],
            read(all_at(&cfg, 410.0)),
            true,
        );
        let choice = choice.unwrap();
        check(&choice);
        assert!(matches!(
            choice.keys,
            KeyDecision::Looked { took: None, .. }
        ));

        // A launch: keys not eligible.
        let (choice, _) = pick_read(
            &cfg,
            &tun(),
            OPUS,
            &usage(),
            &[],
            read(all_at(&cfg, 10.0)),
            false,
        );
        let choice = choice.unwrap();
        check(&choice);
        assert_eq!(choice.keys, KeyDecision::Ineligible);

        let mut bare = claude_config(dir.path(), &["a", "h"]);
        bare.selection.interactive_reserve_profiles = names(&["h"]);
        let (choice, _) = pick_spent(&bare, OPUS, usage(), &[], &["a"]);
        let choice = choice.unwrap();
        check(&choice);
        assert_eq!(choice.keys, KeyDecision::Ineligible);
    }

    #[test]
    fn the_interactive_reserve_stage_releases_the_fable_reserve_too() {
        let dir = crate::testutil::TempDir::new("select-interactive-fable-release");
        let cfg = reserved(&dir, &["a", "h"]);
        // 10 points left, all held for interactive sessions and all under the
        // 45-point Fable hold.
        let usage = || reported(vec![spent("a"), profile("h", 0.0, 90.0, Some(10.0))]);
        for eligible in [true, false] {
            let read = spent_read(all_at(&cfg, 410.0), &["a"]);
            let (choice, _) = pick_read(&cfg, &tun(), OPUS, &usage(), &[], read, eligible);
            let choice = choice.unwrap();
            assert_eq!(choice.account.profile, "h", "{choice:?}");
            assert_eq!(choice.stage, Some(Stage::InteractiveReserve));
            let h = choice.scored.iter().find(|s| s.profile == "h").unwrap();
            assert!((h.score - 0.1).abs() < 1e-9, "{h:?}");
            let passes: Vec<&str> = h
                .notes
                .iter()
                .map(String::as_str)
                .filter(|n| [WITHOUT_RESERVE, WITHOUT_INTERACTIVE].contains(n))
                .collect();
            assert_eq!(passes, [WITHOUT_RESERVE, WITHOUT_INTERACTIVE]);
        }
    }

    #[test]
    fn a_listed_profile_the_selection_cannot_use_holds_nothing() {
        let dir = crate::testutil::TempDir::new("select-interactive-candidates");
        // h has the farther reset; b's 10 points left are all it can hold.
        let usage = || reported(vec![general_at("h", 0.0, 150), general_at("b", 90.0, 100)]);
        let mut cfg = keyed(&dir, &["h", "b"]);
        cfg.selection.interactive_reserve_profiles = names(&["h", "b"]);
        let b_holds = |exclude: &[&str]| {
            let (choice, _) = pick(&cfg, OPUS, usage(), exclude);
            let choice = choice.unwrap();
            assert_eq!(
                held_by(choice.holds.as_deref().unwrap()),
                [("b".to_string(), 10.0, 100.0)]
            );
            took_key(&choice, "team");
            assert_eq!(choice.stage, Some(Stage::ApiKey));
        };
        // Set aside, as by a usage-limit hand-off.
        b_holds(&["h"]);
        std::fs::remove_file(dir.path().join("h.token")).unwrap();
        b_holds(&[]);
    }

    #[test]
    fn the_fable_reserve_stage_keeps_the_interactive_hold() {
        let dir = crate::testutil::TempDir::new("select-interactive-fable-stage");
        let mut cfg = claude_config(dir.path(), &["a", "h"]);
        for p in ["a", "h"] {
            dir.write_file(&format!("{p}.token"), "t\n", 0o600);
        }
        cfg.selection.interactive_reserve_profiles = names(&["h"]);
        let (choice, _) = pick(&cfg, OPUS, reported(vec![held("a"), holder()]), &[]);
        let choice = choice.unwrap();
        assert_eq!(choice.account.profile, "a");
        assert_eq!(choice.stage, Some(Stage::FableReserve));
        let h = &choice.scored[1];
        assert_eq!((h.score, h.held), (0.0, Some(Hold::Interactive)));
        assert!(!choice.scored.iter().any(without_interactive));
    }

    #[test]
    fn the_legacy_order_spends_the_fable_reserve_then_the_key_then_the_interactive_one() {
        let dir = crate::testutil::TempDir::new("select-interactive-legacy");
        let cfg = with_order(reserved(&dir, &["a", "h"]), LEGACY);
        let (choice, _) = pick(&cfg, OPUS, reported(vec![held("a"), holder()]), &[]);
        assert_eq!(choice.unwrap().stage, Some(Stage::FableReserve));

        let usage = reported(vec![spent("a"), holder()]);
        let (choice, _) = pick_spent(&cfg, OPUS, usage.clone(), &[], &["a"]);
        let choice = choice.unwrap();
        took_key(&choice, "team");
        assert_eq!(choice.stage, Some(Stage::ApiKey));

        let read = spent_read(all_at(&cfg, 410.0), &["a"]);
        let (choice, _) = pick_read(&cfg, &tun(), OPUS, &usage, &[], read, true);
        let choice = choice.unwrap();
        assert_eq!(choice.account.profile, "h");
        assert_eq!(choice.stage, Some(Stage::InteractiveReserve));
    }

    #[test]
    fn fable_work_walks_quota_then_the_key_then_the_interactive_reserve() {
        let dir = crate::testutil::TempDir::new("select-interactive-fable");
        let cfg = reserved(&dir, &["a", "h"]);
        let fable_holder = || profile("h", 0.0, 90.0, Some(10.0));
        let usage = reported(vec![spent("a"), fable_holder()]);
        let (choice, _) = pick_spent(&cfg, FABLE, usage.clone(), &[], &["a"]);
        let choice = choice.unwrap();
        took_key(&choice, "team");

        let read = spent_read(all_at(&cfg, 410.0), &["a"]);
        let (choice, _) = pick_read(&cfg, &tun(), FABLE, &usage, &[], read, true);
        let choice = choice.unwrap();
        assert_eq!(choice.account.profile, "h");
        assert_eq!(choice.stage, Some(Stage::InteractiveReserve));
        assert!(!choice.scored.iter().any(without_reserve));

        // At a zero ratio the holder's Fable room still waits for the key.
        let mut zero = cfg.clone();
        zero.selection.fable_general_ratio = 0.0;
        let usage = || {
            reported(vec![
                profile("a", 0.0, 10.0, Some(100.0)),
                profile("h", 0.0, 90.0, Some(10.0)),
            ])
        };
        let fable_spent = |views| read_of(views, &[("a", &[limits::FABLE])]);
        let read = fable_spent(all_at(&zero, 10.0));
        let (choice, _) = pick_read(&zero, &tun(), FABLE, &usage(), &[], read, true);
        let choice = choice.unwrap();
        took_key(&choice, "team");
        assert_eq!(choice.stage, Some(Stage::ApiKey));
        let read = fable_spent(all_at(&zero, 410.0));
        let (choice, _) = pick_read(&zero, &tun(), FABLE, &usage(), &[], read, true);
        let choice = choice.unwrap();
        assert_eq!(choice.account.profile, "h");
        assert_eq!(choice.stage, Some(Stage::InteractiveReserve));
    }

    #[test]
    fn with_every_candidate_spent_the_last_resort_still_takes_the_turn() {
        let dir = crate::testutil::TempDir::new("select-interactive-spent");
        let cfg = reserved(&dir, &["a", "h"]);
        let (choice, _) = pick_read(
            &cfg,
            &tun(),
            OPUS,
            &reported(vec![spent("a"), spent("h")]),
            &[],
            spent_read(all_at(&cfg, 410.0), &["a", "h"]),
            true,
        );
        let choice = choice.unwrap();
        assert_eq!(choice.account.profile, "a");
        assert_eq!(choice.stage, None);
        assert_eq!(choice.holds.as_deref(), Some(&[][..]));
        assert!(!choice.scored.iter().any(without_interactive));
    }

    /// `name`'s layer setting only `ahead_models`.
    fn ahead(name: &str, models: &[&str]) -> Tuning {
        tuned(
            name,
            AccountLayer {
                ahead_models: Some(names(models)),
                ..AccountLayer::default()
            },
        )
    }

    /// A view at `spent` against a pace line at `pace`.
    fn paced_view(spent: f64, pace: f64) -> BudgetView {
        BudgetView {
            pace_usd: pace,
            ..budget_view(spent)
        }
    }

    fn views_of(list: &[(&str, BudgetView)]) -> BTreeMap<String, BudgetView> {
        list.iter()
            .map(|(n, v)| (n.to_string(), v.clone()))
            .collect()
    }

    #[test]
    fn an_under_line_ahead_key_is_taken_ahead_of_a_profile_with_quota() {
        let dir = crate::testutil::TempDir::new("select-paced-ahead");
        let mut cfg = keyed(&dir, &["a", "b"]);
        add_key(&dir, &mut cfg, "zulu", &["*"]);
        let t = ahead("team", &["*fable*"]);
        let usage = reported(vec![spent("a"), fresh("b")]);
        let under = views_of(&[
            ("team", paced_view(10.0, 100.0)),
            ("zulu", paced_view(0.0, 100.0)),
        ]);

        let (choice, calls) = pick_tuned(&cfg, &t, FABLE, &usage, &[], under.clone(), true);
        let choice = choice.unwrap();
        took_key(&choice, "team");
        assert_eq!(calls, 1);
        assert_eq!(choice.stage, Some(Stage::ApiKeyPaced));
        assert_eq!(choice.keys, KeyDecision::Paced);
        assert_eq!(
            choice.key_notes,
            vec![format!(
                "API key team takes {FABLE} ahead of quota: $10.00 of $100.00 pace line \
                 ($420.00 budget, line ends 2026-10-01T00:00:00Z)"
            )]
        );
        // The quota pass's table is kept.
        assert_eq!(choice.scored.len(), 2);
        assert!(choice.stage_note().is_none());
        assert_eq!(
            choice.paced,
            PacedDecision::Looked {
                took: Some("team".into()),
                passed: vec![("zulu".into(), "ahead_models do not match".into())],
            }
        );
        let rows = key_rows(&cfg, &t, FABLE, &choice, &under);
        assert!(rows[0].used);
        assert_eq!(rows[1].why_not.as_deref(), Some("key team was taken first"));
        assert!(rows[0].ahead_set && rows[0].ahead_match);
        assert_eq!(rows[0].ahead_why_not, None);
        assert!(!rows[1].ahead_set && !rows[1].ahead_match);
        assert_eq!(
            rows[1].ahead_why_not.as_deref(),
            Some("ahead_models do not match")
        );

        // A model outside ahead_models: the profile with quota.
        let (choice, _) = pick_tuned(&cfg, &t, OPUS, &usage, &[], under.clone(), true);
        let choice = choice.unwrap();
        assert_eq!(choice.account.profile, "b");
        assert_eq!(choice.stage, Some(Stage::Quota));
        assert_eq!(choice.keys, KeyDecision::ProfileWon);
        assert_eq!(choice.paced, PacedDecision::NotApplicable);
        let rows = key_rows(&cfg, &t, OPUS, &choice, &under);
        assert!(rows[0].ahead_set && !rows[0].ahead_match);
        assert_eq!(
            rows[0].ahead_why_not.as_deref(),
            Some("ahead_models do not match")
        );

        // At the line, the profile with quota; the key row says why.
        let at_line = views_of(&[
            ("team", paced_view(100.0, 100.0)),
            ("zulu", paced_view(0.0, 100.0)),
        ]);
        let (choice, _) = pick_tuned(&cfg, &t, FABLE, &usage, &[], at_line.clone(), true);
        let choice = choice.unwrap();
        assert_eq!(choice.account.profile, "b");
        assert_eq!(choice.stage, Some(Stage::Quota));
        assert!(choice.key_notes.is_empty());
        let rows = key_rows(&cfg, &t, FABLE, &choice, &at_line);
        assert_eq!(
            rows[0].ahead_why_not.as_deref(),
            Some("over its pace line: $100.00 of $100.00")
        );
        assert_eq!(
            rows[0].why_not.as_deref(),
            Some("a profile can take the work")
        );

        // No ahead_models anywhere: the profile, as without the stage.
        let (choice, _) = pick_tuned(&cfg, &tun(), FABLE, &usage, &[], under.clone(), true);
        let choice = choice.unwrap();
        assert_eq!(choice.account.profile, "b");
        assert_eq!(choice.paced, PacedDecision::NotApplicable);

        // A launch never considers keys.
        let (choice, _) = pick_tuned(&cfg, &t, FABLE, &usage, &[], under.clone(), false);
        let choice = choice.unwrap();
        assert_eq!(choice.account.profile, "b");
        assert_eq!(choice.keys, KeyDecision::Ineligible);
        assert_eq!(choice.paced, PacedDecision::NotApplicable);
        let rows = key_rows(&cfg, &t, FABLE, &choice, &under);
        assert_eq!(
            rows[0].ahead_why_not.as_deref(),
            Some("keys are not eligible for this turn")
        );
        assert_eq!(
            rows[1].ahead_why_not.as_deref(),
            Some("ahead_models do not match")
        );
    }

    #[test]
    fn a_key_after_the_paced_take_is_reported_as_taken_first() {
        let dir = crate::testutil::TempDir::new("select-paced-rows");
        let mut cfg = keyed(&dir, &["a"]);
        add_key(&dir, &mut cfg, "zulu", &["*"]);
        let layer = || AccountLayer {
            ahead_models: Some(names(&["*fable*"])),
            ..AccountLayer::default()
        };
        let t = Tuning::default().overlay(&TuningLayer {
            accounts: BTreeMap::from([
                ("team".to_string(), layer()),
                ("zulu".to_string(), layer()),
            ]),
            ..TuningLayer::default()
        });
        let usage = reported(vec![fresh("a")]);
        let under = views_of(&[
            ("team", paced_view(10.0, 100.0)),
            ("zulu", paced_view(0.0, 100.0)),
        ]);
        let (choice, _) = pick_tuned(&cfg, &t, FABLE, &usage, &[], under.clone(), true);
        let choice = choice.unwrap();
        took_key(&choice, "team");
        let rows = key_rows(&cfg, &t, FABLE, &choice, &under);
        assert_eq!(rows[0].ahead_why_not, None);
        assert_eq!(
            rows[1].ahead_why_not.as_deref(),
            Some("key team was taken first")
        );
    }

    #[test]
    fn the_paced_stage_needs_the_other_hosts_but_not_usage_data_or_profiles() {
        let dir = crate::testutil::TempDir::new("select-paced-broker");
        let cfg = keyed(&dir, &["a", "b"]);
        let t = ahead("team", &["*fable*"]);
        let unread = BudgetView {
            remote: false,
            broker_unreadable: true,
            ..paced_view(10.0, 100.0)
        };

        // Broker unreadable: passed over here, a profile with quota takes it.
        let usage = reported(vec![spent("a"), fresh("b")]);
        let (choice, _) = pick_read(
            &cfg,
            &t,
            FABLE,
            &usage,
            &[],
            spent_read(views_of(&[("team", unread.clone())]), &["a"]),
            true,
        );
        assert_eq!(choice.unwrap().account.profile, "b");
        let (took, passed) = pick_paced_key(&cfg, &t, &empty_env(), FABLE, &[], &|| {
            views_of(&[("team", unread.clone())])
        });
        assert!(took.is_none());
        assert_eq!(
            passed,
            vec![(
                "team".to_string(),
                "spend on other hosts unknown (the broker could not be read)".to_string()
            )]
        );
        // ... and the api-key stage still takes it when no profile can.
        let dry = reported(vec![spent("a"), spent("b")]);
        let (choice, _) = pick_read(
            &cfg,
            &t,
            FABLE,
            &dry,
            &[],
            spent_read(views_of(&[("team", unread)]), &["a", "b"]),
            true,
        );
        let choice = choice.unwrap();
        took_key(&choice, "team");
        assert_eq!(choice.stage, Some(Stage::ApiKey));

        // Bus off: this host's figure is the whole picture.
        let off = BudgetView {
            remote: false,
            ..paced_view(10.0, 100.0)
        };
        let (choice, _) = pick_tuned(
            &cfg,
            &t,
            FABLE,
            &usage,
            &[],
            views_of(&[("team", off.clone())]),
            true,
        );
        let choice = choice.unwrap();
        assert_eq!(choice.stage, Some(Stage::ApiKeyPaced));
        assert!(
            choice.key_notes[0].ends_with(" (spend: this host only)"),
            "{choice:?}"
        );

        // Usage data unavailable, or the daemon offline: still the key.
        let offline = UsageSource::Report(UsageReport {
            daemon_status: Some("offline".into()),
            ..report(vec![spent("a"), fresh("b")])
        });
        for usage in [UsageSource::Unavailable("refused".into()), offline] {
            let (choice, _) = pick_tuned(
                &cfg,
                &t,
                FABLE,
                &usage,
                &[],
                views_of(&[("team", off.clone())]),
                true,
            );
            let choice = choice.unwrap();
            took_key(&choice, "team");
            assert_eq!(choice.stage, Some(Stage::ApiKeyPaced));
        }

        // A continuation off a limited profile.
        let (choice, _) = pick_tuned(
            &cfg,
            &t,
            FABLE,
            &usage,
            &["b"],
            views_of(&[("team", off.clone())]),
            true,
        );
        assert_eq!(choice.unwrap().stage, Some(Stage::ApiKeyPaced));

        // No credentialed profile at all: the key, and nothing bails.
        let mut bare = claude_config(dir.path(), &["nocred"]);
        add_key(&dir, &mut bare, "team", &["*"]);
        let (choice, calls) = pick_tuned(
            &bare,
            &t,
            FABLE,
            &usage,
            &[],
            views_of(&[("team", off)]),
            true,
        );
        let choice = choice.unwrap();
        took_key(&choice, "team");
        assert_eq!(choice.stage, Some(Stage::ApiKeyPaced));
        assert_eq!(calls, 1);
    }

    #[test]
    fn the_api_key_stage_spends_an_in_budget_key_on_any_model_above_its_line() {
        let dir = crate::testutil::TempDir::new("select-paced-overflow");
        let cfg = keyed(&dir, &["a"]);
        let t = ahead("team", &["*fable*"]);
        let dry = reported(vec![spent("a")]);
        let over = views_of(&[("team", paced_view(150.0, 100.0))]);
        let pick_dry = |t: &Tuning, model: &str, views: BTreeMap<String, BudgetView>| {
            pick_read(&cfg, t, model, &dry, &[], spent_read(views, &["a"]), true)
        };

        let (choice, _) = pick_dry(&t, FABLE, over.clone());
        let choice = choice.unwrap();
        took_key(&choice, "team");
        assert_eq!(choice.stage, Some(Stage::ApiKey));

        let (choice, _) = pick_dry(&t, OPUS, over.clone());
        let choice = choice.unwrap();
        took_key(&choice, "team");
        assert_eq!(choice.stage, Some(Stage::ApiKey));

        // The budget is the only limit.
        let broke = paced_view(400.0, 100.0);
        assert!(!broke.in_budget());
        let (choice, _) = pick_dry(&t, OPUS, views_of(&[("team", broke.clone())]));
        let choice = choice.unwrap();
        assert_eq!(choice.account.profile, "a");
        assert_eq!(
            choice.keys,
            KeyDecision::Looked {
                took: None,
                passed: vec![("team".to_string(), budget_reason(&broke))],
            }
        );

        let unread = BudgetView {
            remote: false,
            broker_unreadable: true,
            ..paced_view(50.0, 100.0)
        };
        let (choice, _) = pick_dry(&t, OPUS, views_of(&[("team", unread)]));
        let choice = choice.unwrap();
        took_key(&choice, "team");
        assert_eq!(choice.stage, Some(Stage::ApiKey));

        // A key with no ahead_models is not paced either.
        let (choice, _) = pick_dry(&tun(), OPUS, over);
        took_key(&choice.unwrap(), "team");
    }

    #[test]
    fn a_dry_spell_spends_past_the_line_and_the_paced_stage_waits_for_it() {
        let dir = crate::testutil::TempDir::new("select-paced-month");
        let cfg = keyed(&dir, &["a", "b"]);
        let t = ahead("team", &["*fable*"]);
        let key = &cfg.api_keys["team"];
        let line_at = |when: &str| {
            crate::budget::pace_line(key, 0.0, when.parse().unwrap())
                .unwrap()
                .pace_usd
        };
        let mid = line_at("2026-09-16T00:00:00Z");
        let later = line_at("2026-09-17T00:00:00Z");
        assert!(later > mid);
        let at = |spent: f64, pace: f64| views_of(&[("team", paced_view(spent, pace))]);
        let dry = reported(vec![spent("a"), spent("b")]);

        // A dry spell: an Opus turn takes the key at the line ...
        let (choice, _) = pick_tuned(&cfg, &t, OPUS, &dry, &[], at(mid, mid), true);
        let choice = choice.unwrap();
        took_key(&choice, "team");
        assert_eq!(choice.stage, Some(Stage::ApiKey));
        // ... and past where the line will be a day later.
        let (choice, _) = pick_tuned(&cfg, &t, OPUS, &dry, &[], at(later + 1.0, mid), true);
        let choice = choice.unwrap();
        took_key(&choice, "team");
        assert_eq!(choice.stage, Some(Stage::ApiKey));

        let quota = reported(vec![spent("a"), fresh("b")]);
        let (choice, _) = pick_tuned(&cfg, &t, FABLE, &quota, &[], at(later + 1.0, later), true);
        let choice = choice.unwrap();
        assert_eq!(choice.account.profile, "b");
        assert_eq!(choice.stage, Some(Stage::Quota));
        assert_eq!(
            choice.paced,
            PacedDecision::Looked {
                took: None,
                passed: vec![(
                    "team".to_string(),
                    paced_view(later + 1.0, later).pace_reason()
                )],
            }
        );

        // Once the line has risen past the spend, the Fable turn goes ahead
        // of quota.
        let (choice, _) = pick_tuned(&cfg, &t, FABLE, &quota, &[], at(mid, later), true);
        let choice = choice.unwrap();
        took_key(&choice, "team");
        assert_eq!(choice.stage, Some(Stage::ApiKeyPaced));
    }

    #[test]
    fn ahead_keys_are_tried_by_weight_then_name_and_passed_over_for_their_reasons() {
        let dir = crate::testutil::TempDir::new("select-paced-order");
        let mut cfg = keyed(&dir, &["a"]);
        for k in ["alpha", "beta", "gone", "out", "zulu", "opus-only"] {
            add_key(&dir, &mut cfg, k, &["*"]);
        }
        cfg.api_keys.get_mut("opus-only").unwrap().models = names(&["*opus*"]);
        std::fs::remove_file(dir.path().join("gone.key")).unwrap();
        let fable = Some(names(&["*fable*"]));
        let layer = |weight: Option<f64>| AccountLayer {
            ahead_models: fable.clone(),
            priority: priority(weight, None),
            ..AccountLayer::default()
        };
        let t = Tuning::default().overlay(&TuningLayer {
            accounts: BTreeMap::from([
                ("alpha".to_string(), layer(None)),
                ("beta".to_string(), layer(None)),
                ("gone".to_string(), layer(None)),
                ("out".to_string(), layer(None)),
                ("zulu".to_string(), layer(Some(2.0))),
                ("opus-only".to_string(), layer(None)),
            ]),
            ..TuningLayer::default()
        });
        let mut views = all_at(&cfg, 10.0);
        for v in views.values_mut() {
            v.pace_usd = 100.0;
        }
        views.get_mut("out").unwrap().exhausted = Some(claude_usage_mqtt_core::Exhausted::new(
            "2026-09-18T11:00:00Z".parse().unwrap(),
            None,
            None,
        ));
        let pick = |views: BTreeMap<String, BudgetView>, exclude: &[&str]| {
            let calls = std::cell::Cell::new(0);
            let out = pick_paced_key(&cfg, &t, &empty_env(), FABLE, &names(exclude), &|| {
                calls.set(calls.get() + 1);
                views.clone()
            });
            assert_eq!(calls.get(), 1);
            out
        };

        let (took, passed) = pick(views.clone(), &["beta"]);
        assert_eq!(took.unwrap().0, "zulu");
        let gone = format!("no key file at {}", dir.path().join("gone.key").display());
        assert_eq!(
            passed,
            vec![
                ("beta".to_string(), "set aside".to_string()),
                ("gone".to_string(), gone.clone()),
                ("opus-only".to_string(), "models do not match".to_string()),
                ("team".to_string(), "ahead_models do not match".to_string()),
            ]
        );

        // zulu over its line: then by name, with alpha taken.
        views.get_mut("zulu").unwrap().spent_usd = 100.0;
        let (took, passed) = pick(views.clone(), &["beta"]);
        assert_eq!(took.unwrap().0, "alpha");
        assert!(passed.contains(&(
            "zulu".to_string(),
            "over its pace line: $100.00 of $100.00".to_string()
        )));
        // A key after the one taken is not tried.
        assert!(!passed.iter().any(|(n, _)| n == "out"));

        // alpha missing its view, out exhausted: nothing is taken.
        views.remove("alpha");
        let (took, passed) = pick(views, &["beta"]);
        assert!(took.is_none());
        assert!(passed.contains(&("alpha".to_string(), "no budget view".to_string())));
        assert!(passed.contains(&(
            "out".to_string(),
            "exhausted since 2026-09-18T11:00:00Z".to_string()
        )));
    }
}

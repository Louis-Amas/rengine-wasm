//! Signature-history walks for `discover_activity`.
//!
//! Solana only pages history **backwards** (`getSignaturesForAddress` with
//! `before` / `until`), so the opaque cursor stores, per account:
//!
//! * `until` — newest signature already processed by an earlier walk (lower
//!   bound of the next walk);
//! * `before` — continuation of the walk in progress (oldest signature of
//!   the last page);
//! * `top` — newest signature seen in the walk in progress; becomes `until`
//!   once the walk ends;
//! * `floor_slot` — the `window.from` of the walk that created the cursor.
//!   Callers pass an explicit lower bound only on their first look at a
//!   wallet, so every later walk (and every continuation page of a walk in
//!   progress) stops at this slot instead of paging into the account's
//!   whole history.
//!
//! The owner and (when `scan_token_accounts` is on) every known token
//! account each have their own walk because incoming SPL transfers list the
//! token account, not the owner, among the transaction's accounts.
//!
//! A walk ends when a page is shorter than the requested limit or when it
//! reaches the lower bound. When it does so before processing anything (the
//! page's newest in-range entry is already older than the bound) that entry
//! still becomes `until`, so the cursor always keeps a lower bound once the
//! account has history. A short page with `until` set is *verified* with a
//! one-signature probe (`before = oldest`): if the node's next-older
//! signature is not `until`, its history is truncated and a
//! [`GapKind::MissingHistory`] gap is reported. The cursor is always
//! returned (it carries the `until` bounds); `more` says whether another
//! page is pending. A token account that is no longer listed by
//! `getTokenAccountsByOwner` is walked to completion once more
//! (`closed_final`) and then left alone until it shows up live again.

use rengine_types::{
    relay::{CoverageGap, CoverageScope, GapKind, TxId},
    Timestamp,
};
use serde::{Deserialize, Serialize};
use solana::SignatureInfo;
use std::collections::BTreeMap;

use crate::chain::DiscoveryWindow;

pub(crate) const DEFAULT_PAGE_LIMIT: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SignatureAt {
    pub signature: String,
    pub slot: u64,
}

impl From<&SignatureInfo> for SignatureAt {
    fn from(info: &SignatureInfo) -> Self {
        Self {
            signature: info.signature.clone(),
            slot: info.slot,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WalkCursor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<SignatureAt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<SignatureAt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top: Option<SignatureAt>,
    /// Token account only: it was walked to completion *after* it stopped
    /// being listed by `getTokenAccountsByOwner`. A closed account's history
    /// cannot grow, so it is not walked again unless it becomes live again.
    #[serde(default, skip_serializing_if = "is_false")]
    pub closed_final: bool,
    /// Lowest slot this account's walks may reach: the last explicit
    /// `window.from` the caller passed. Honoured whenever a walk runs without
    /// an explicit lower bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub floor_slot: Option<u64>,
}

const fn is_false(value: &bool) -> bool {
    !*value
}

impl WalkCursor {
    /// Never walked and not walking (a remembered floor alone does not count
    /// as history).
    pub(crate) const fn is_fresh(&self) -> bool {
        self.until.is_none() && self.before.is_none() && self.top.is_none()
    }

    /// Whether a page should be fetched for this account now.
    pub(crate) const fn needs_walk(&self, is_live: bool) -> bool {
        is_live || !self.closed_final
    }
}

/// Opaque `discover_activity` cursor (JSON).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ActivityCursor {
    #[serde(default)]
    pub owner: WalkCursor,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub token_accounts: BTreeMap<String, WalkCursor>,
}

impl ActivityCursor {
    /// `None` / empty = fresh. A bare signature (legacy "last signature"
    /// cursor) is treated as the owner's `until` bound so polling never
    /// re-walks deep history.
    pub(crate) fn parse(text: Option<&str>) -> Self {
        let Some(text) = text.map(str::trim).filter(|t| !t.is_empty()) else {
            return Self::default();
        };
        if let Ok(cursor) = serde_json::from_str::<Self>(text) {
            return cursor;
        }
        match TxId::svm(text) {
            Ok(sig) => Self {
                owner: WalkCursor {
                    until: Some(SignatureAt {
                        signature: sig.as_str().to_string(),
                        slot: 0,
                    }),
                    ..WalkCursor::default()
                },
                token_accounts: BTreeMap::new(),
            },
            Err(_) => Self::default(),
        }
    }

    pub(crate) fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }
}

/// A check the caller must run before declaring the walk complete.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Verification {
    /// Page was short: probe `before = oldest`, expect `until`.
    AfterOldest {
        oldest: SignatureAt,
        until: SignatureAt,
    },
    /// Page was empty: probe the newest signature; an empty answer means the
    /// node has no history for the account.
    Newest { until: SignatureAt },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PageOutcome {
    pub txs: Vec<TxId>,
    pub walk: WalkCursor,
    /// Entries the node returned before window filtering.
    pub page_len: usize,
    /// Another page is pending (`walk.before` set).
    pub more: bool,
    pub verify: Option<Verification>,
    pub gaps: Vec<CoverageGap>,
}

/// Request parameters for the next page of `walk`.
pub(crate) fn page_request(walk: &WalkCursor) -> (Option<&str>, Option<&str>) {
    (
        walk.before.as_ref().map(|s| s.signature.as_str()),
        walk.until.as_ref().map(|s| s.signature.as_str()),
    )
}

pub(crate) fn page_limit(window: &DiscoveryWindow) -> usize {
    if window.limit == 0 {
        DEFAULT_PAGE_LIMIT
    } else {
        window.limit.min(solana::MAX_SIGNATURES_LIMIT)
    }
}

/// Fold one page (newest first) into the walk.
///
/// The lower bound is `window.from` when given (and remembered as the walk's
/// `floor_slot`), otherwise the remembered floor.
pub(crate) fn apply_page(
    walk: &WalkCursor,
    page: &[SignatureInfo],
    window: &DiscoveryWindow,
    limit: usize,
    scope: &CoverageScope,
    now: Timestamp,
) -> PageOutcome {
    let mut walk = walk.clone();
    if window.from.is_some() {
        walk.floor_slot = window.from;
    }
    let floor = walk.floor_slot;
    let mut txs = Vec::new();
    let mut gaps = Vec::new();
    let mut stopped_by_window = false;

    for entry in page {
        if window.to.is_some_and(|to| entry.slot > to) {
            // Newer than the window: not processed now, so it must not
            // become the `until` bound either.
            continue;
        }
        if floor.is_some_and(|from| entry.slot < from) {
            if walk.top.is_none() {
                // Nothing in range has been processed yet, so `finish` would
                // leave the walk without a lower bound and the next one
                // would page through the account's whole history. The newest
                // out-of-range signature is a safe bound: everything newer
                // than it is either in range or newer than `to` (and must be
                // seen again anyway).
                walk.until = Some(SignatureAt::from(entry));
            }
            stopped_by_window = true;
            break;
        }
        if walk.top.is_none() {
            walk.top = Some(SignatureAt::from(entry));
        }
        match TxId::svm(&entry.signature) {
            Ok(tx) => txs.push(tx),
            Err(e) => gaps.push(CoverageGap::new(
                scope.clone(),
                GapKind::Other,
                format!("signature `{}` not decodable: {e}", entry.signature),
                now,
            )),
        }
    }

    let full_page = page.len() >= limit;
    let mut verify = None;
    let more;
    if stopped_by_window {
        finish(&mut walk);
        more = false;
    } else if full_page {
        walk.before = page.last().map(SignatureAt::from);
        more = true;
    } else {
        if let Some(until) = walk.until.clone() {
            // The oldest signature this walk has passed: the page's last
            // entry, or — for an empty continuation page — the previous
            // page's oldest (`before`).
            let oldest = page
                .last()
                .map(SignatureAt::from)
                .or_else(|| walk.before.clone());
            verify = Some(match oldest {
                Some(oldest) => Verification::AfterOldest { oldest, until },
                None => Verification::Newest { until },
            });
        }
        finish(&mut walk);
        more = false;
    }

    PageOutcome {
        txs,
        walk,
        page_len: page.len(),
        more,
        verify,
        gaps,
    }
}

/// End the walk: the newest processed signature becomes the lower bound of
/// the next one.
fn finish(walk: &mut WalkCursor) {
    if let Some(top) = walk.top.take() {
        walk.until = Some(top);
    }
    walk.before = None;
}

/// Interpret the probe answer. `None` = complete; `Some(gap)` = the node's
/// history does not connect to the cursor.
pub(crate) fn resolve_verification(
    verification: &Verification,
    probe: &[SignatureInfo],
    scope: &CoverageScope,
    now: Timestamp,
) -> Option<CoverageGap> {
    match verification {
        Verification::AfterOldest { oldest, until } => match probe.first() {
            Some(next) if next.signature == until.signature => None,
            Some(next) => Some(CoverageGap::new(
                scope.clone(),
                GapKind::MissingHistory {
                    from: until.slot,
                    to: oldest.slot,
                },
                format!(
                    "history below {} continues with {} (slot {}) instead of cursor {} (slot {}); node history is inconsistent or truncated",
                    oldest.signature, next.signature, next.slot, until.signature, until.slot
                ),
                now,
            )),
            None => Some(CoverageGap::new(
                scope.clone(),
                GapKind::MissingHistory {
                    from: until.slot,
                    to: oldest.slot,
                },
                format!(
                    "node history ends at {} (slot {}) before reaching cursor {} (slot {})",
                    oldest.signature, oldest.slot, until.signature, until.slot
                ),
                now,
            )),
        },
        // Any newest signature is fine here (new activity since the page was
        // read is picked up by the next poll); only *no* history is a gap.
        Verification::Newest { until } => probe.is_empty().then(|| {
            CoverageGap::new(
                scope.clone(),
                GapKind::MissingHistory {
                    from: until.slot,
                    to: until.slot,
                },
                format!(
                    "node returns no signature history at all although cursor {} (slot {}) was seen before",
                    until.signature, until.slot
                ),
                now,
            )
        }),
    }
}

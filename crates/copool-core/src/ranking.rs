//! Quota ranking of the cards and their switches, and the cards' order on
//! the account page, which the widgets follow.
use crate::{models::AccountSummary, pool::Pool};
/// The usage score of a card of `pool` (`UsageSnapshot::remaining_score`,
/// weighed by its plan, as the proxies rank by); 0 without usage.
pub(crate) fn remaining_score(pool: Pool, a: &AccountSummary) -> f64 {
    a.usage
        .as_ref()
        .map_or(0.0, |u| u.remaining_score(pool, a.plan_type.as_deref()))
}
pub(crate) fn sort_for_display(pool: Pool, accounts: &mut [AccountSummary]) {
    let score = |a: &AccountSummary| remaining_score(pool, a);
    accounts.sort_by(|a, b| {
        b.is_current
            .cmp(&a.is_current)
            .then_with(|| score(b).total_cmp(&score(a)))
            .then(a.added_at.cmp(&b.added_at))
    });
}
/// The cards in the account page's order (`providerGroups` and
/// `orderEntries` in `desktop/ui/presentation.js`), from the pool's list as
/// ranked by [`sort_for_display`] and its saved order (`AccountOrder`): a
/// Sub2api provider's cards gathered where its first card stands, in their
/// Sub2api account id order, under the key `sub2api:<provider>`; the saved
/// keys first, in that order, then the cards not saved, as ranked; the
/// current card always first.
pub(crate) fn in_card_order(
    accounts: Vec<AccountSummary>,
    order: &[String],
) -> Vec<AccountSummary> {
    fn key(a: &AccountSummary) -> &str {
        a.refresh
            .as_ref()
            .map(|r| r.key.as_str())
            .filter(|k| k.starts_with("sub2api:"))
            .unwrap_or(&a.id)
    }
    // The number ending a Sub2api card's id, as the page reads it.
    fn sub2api_id(a: &AccountSummary) -> u64 {
        a.id.rsplit_once('-')
            .map(|(_, n)| n)
            .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    }
    let mut entries: Vec<(String, Vec<AccountSummary>)> = vec![];
    for account in accounts {
        let k = key(&account).to_owned();
        match entries.iter_mut().find(|(e, _)| *e == k) {
            Some((_, group)) => group.push(account),
            None => entries.push((k, vec![account])),
        }
    }
    for (_, group) in &mut entries {
        group.sort_by_key(sub2api_id);
    }
    // A key saved twice stands where it was saved last, as in the page.
    let rank: std::collections::HashMap<&str, usize> = order
        .iter()
        .enumerate()
        .map(|(i, k)| (k.as_str(), i))
        .collect();
    entries.sort_by_key(|(k, _)| rank.get(k.as_str()).copied().unwrap_or(usize::MAX));
    entries.sort_by_key(|(_, group)| !group.iter().any(|a| a.is_current));
    entries.into_iter().flat_map(|(_, group)| group).collect()
}
pub(crate) fn best(pool: Pool, accounts: &[AccountSummary]) -> Option<&AccountSummary> {
    let score = |a: &AccountSummary| remaining_score(pool, a);
    accounts.iter().max_by(|a, b| score(a).total_cmp(&score(b)))
}
pub(crate) fn exhausted(a: &AccountSummary) -> bool {
    a.usage.as_ref().is_some_and(|u| {
        [&u.five_hour, &u.one_week, &u.one_month]
            .iter()
            .any(|w| w.as_ref().is_some_and(|w| w.used_percent >= 100.0))
    })
}
pub(crate) fn auto_switch_target(
    pool: Pool,
    accounts: &[AccountSummary],
) -> Option<&AccountSummary> {
    let score = |a: &AccountSummary| remaining_score(pool, a);
    // A Sub2api provider's accounts, on its one card, are current together:
    // it is exhausted once each is exhausted or unavailable, as a single
    // account is.
    let current: Vec<_> = accounts.iter().filter(|a| a.is_current).collect();
    let spent: Vec<_> = current.iter().filter(|a| exhausted(a)).collect();
    if spent.is_empty() || current.iter().any(|a| a.available && !exhausted(a)) {
        return None;
    }
    let floor = spent.iter().map(|a| score(a)).fold(f64::MIN, f64::max);
    accounts
        .iter()
        .filter(|a| !a.is_current && a.available && !exhausted(a) && score(a) > floor)
        .max_by(|a, b| score(a).total_cmp(&score(b)))
}

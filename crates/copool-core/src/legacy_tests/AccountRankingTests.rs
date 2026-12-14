use super::account;
use crate::{ranking::*, Pool};
#[test]
fn testPickBestAccountChoosesMostRemainingQuota() {
    let a = [
        account("c", 80., 90., false),
        account("b", 40., 30., false),
        account("a", 15., 30., false),
    ];
    assert_eq!(best(Pool::Codex, &a).unwrap().id, "a");
}
#[test]
fn testSortForDisplayPinsCurrentAccountFirst() {
    let mut a = [
        account("medium", 40., 40., false),
        account("best", 10., 10., false),
        account("current", 95., 95., true),
    ];
    sort_for_display(Pool::Codex, &mut a);
    assert_eq!(a.map(|a| a.id), ["current", "best", "medium"]);
}
#[test]
fn testSortForDisplayKeepsBestRemainingOrderForNonCurrentAccounts() {
    let mut a = [
        account("worst", 90., 90., false),
        account("current", 20., 20., true),
        account("best", 10., 10., false),
    ];
    sort_for_display(Pool::Codex, &mut a);
    assert_eq!(a.map(|a| a.id), ["current", "best", "worst"]);
}
#[test]
fn testAutoSwitchTargetIsNilWhenCurrentAccountNotExhausted() {
    assert!(auto_switch_target(
        Pool::Codex,
        &[
            account("current", 60., 70., true),
            account("better", 10., 15., false)
        ]
    )
    .is_none());
}
#[test]
fn testAutoSwitchTargetChoosesBestAlternativeWhenCurrentIsExhausted() {
    let a = [
        account("current", 100., 95., true),
        account("other", 40., 25., false),
        account("best", 20., 15., false),
    ];
    assert_eq!(auto_switch_target(Pool::Codex, &a).unwrap().id, "best");
}
#[test]
fn testAutoSwitchTargetIsNilWhenCurrentHasOnePercentRemaining() {
    assert!(auto_switch_target(
        Pool::Codex,
        &[
            account("current", 99., 95., true),
            account("best", 20., 15., false),
            account("other", 40., 25., false)
        ]
    )
    .is_none());
}
#[test]
fn testAutoSwitchTargetIsNilWhenCurrentHasOnePercentRemainingButAlternativesAreWorse() {
    assert!(auto_switch_target(
        Pool::Codex,
        &[
            account("current", 99., 100., true),
            account("exhausted", 100., 100., false)
        ]
    )
    .is_none());
}
#[test]
fn testAutoSwitchTargetIsNilWhenNoCurrentAccount() {
    assert!(auto_switch_target(
        Pool::Codex,
        &[account("a", 100., 100., false), account("b", 5., 5., false)]
    )
    .is_none());
}
#[test]
fn testAutoSwitchTargetIsNilWhenCurrentExhaustedButNoAlternative() {
    assert!(auto_switch_target(Pool::Codex, &[account("current", 100., 100., true)]).is_none());
}
#[test]
fn testAutoSwitchTargetKeepsProviderWhileAnyOfItsAccountsHasQuota() {
    // A Sub2api provider in use: all its accounts are current.
    let a = [
        account("spent", 0., 100., true),
        account("left", 50., 0., true),
        account("other", 10., 10., false),
    ];
    assert!(auto_switch_target(Pool::Codex, &a).is_none());
}
#[test]
fn testAutoSwitchTargetLeavesProviderOnceEveryAccountIsExhausted() {
    let mut paused = account("paused", 20., 20., true);
    paused.available = false;
    let a = [
        account("spent", 0., 100., true),
        account("worn", 100., 50., true),
        paused,
        account("other", 10., 10., false),
    ];
    assert_eq!(auto_switch_target(Pool::Codex, &a).unwrap().id, "other");
}
#[test]
fn testPlansWeighWhatIsLeftSoAUsedFreeAccountRanksBelowAPaidOne() {
    let plan = |id: &str, plan: &str, week: f64, hour: f64| {
        let mut a = account(id, week, hour, false);
        a.usage.as_mut().unwrap().plan_type = Some(plan.into());
        a
    };
    // Codex Free: half its month left and no five-hour window.
    let mut free = plan("free", "free", 0., 0.);
    let usage = free.usage.as_mut().unwrap();
    usage.one_month = usage.one_week.take().map(|mut w| {
        w.used_percent = 50.;
        w.window_seconds = 30 * 24 * 60 * 60;
        w
    });
    usage.five_hour = None;
    let mut a = [
        free,
        plan("plus", "plus", 60., 50.),
        plan("pro", "pro", 70., 70.),
        plan("spent-pro", "pro", 90., 90.),
    ];
    sort_for_display(Pool::Codex, &mut a);
    // Plus 43, Pro 20x 2 x 30 = 60, Free 0.3 x 65 = 19.5, Pro 2 x 10 = 20.
    assert_eq!(a.map(|a| a.id), ["pro", "plus", "spent-pro", "free"]);
    // A fresh entry plan still ranks above a 20x one with less than half left.
    let mut a = [plan("pro", "pro", 60., 60.), plan("plus", "plus", 0., 0.)];
    sort_for_display(Pool::Codex, &mut a);
    assert_eq!(a.map(|a| a.id), ["plus", "pro"]);
}
#[test]
fn testPlanWeightsReadEachPoolsPlanNames() {
    let cases = [
        (Pool::Codex, None, 1.0),
        (Pool::Codex, Some("free"), 0.3),
        (Pool::Codex, Some("plus"), 1.0),
        (Pool::Codex, Some("team"), 1.0),
        (Pool::Codex, Some("prolite"), 1.5),
        (Pool::Codex, Some("pro"), 2.0),
        (Pool::Codex, Some("promax"), 2.5),
        (Pool::Claude, Some("pro"), 1.0),
        (Pool::Claude, Some("free"), 0.3),
        (Pool::Claude, Some("max"), 1.5),
        (Pool::Claude, Some("max 5x"), 1.5),
        (Pool::Claude, Some("MAX_20X"), 2.0),
        (Pool::Claude, Some("claude_max 20x"), 2.0),
        (Pool::Claude, Some("ultra"), 2.0),
        (Pool::Antigravity, Some("pro"), 1.0),
        (Pool::Antigravity, Some("free"), 0.3),
        (Pool::Antigravity, Some("ultra 5x"), 1.5),
        (Pool::Antigravity, Some("ultra"), 2.0),
        (Pool::Antigravity, Some("ultra 20x"), 2.0),
        (Pool::Grok, Some("SuperGrok"), 1.0),
        (Pool::Grok, Some("SuperGrok Lite"), 1.0),
        (Pool::Grok, Some("SUPER_GROK_PLUS"), 1.5),
        (Pool::Grok, Some("SuperGrok Plus"), 1.5),
        (Pool::Grok, Some("SuperGrok Heavy"), 2.0),
        (Pool::Grok, Some("Free"), 0.3),
    ];
    for (pool, plan, weight) in cases {
        assert_eq!(pool.plan_weight(plan), weight, "{pool:?} {plan:?}");
    }
}

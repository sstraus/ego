use super::*;
use tokio::time::{Instant as TokioInstant, advance};

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn now() -> Instant {
    TokioInstant::now().into_std()
}

// Catches: subtracting stops that ended before the clock was started.
#[tokio::test(start_paused = true)]
async fn a_clock_started_after_a_finished_suspension_is_not_reduced_by_it() {
    let mut ledger = Ledger::new();
    ledger.begin(now());
    advance(ms(150)).await;
    ledger.finish(now());

    let clock = ledger.start_clock(now());
    advance(ms(80)).await;
    assert_eq!(ledger.elapsed(&clock, now()), ms(80));
}

// Catches: the most recent stop overwrites the preceding stop.
#[tokio::test(start_paused = true)]
async fn two_consecutive_suspensions_are_both_discounted() {
    let mut ledger = Ledger::new();
    let clock = ledger.start_clock(now());
    for _ in 0..2 {
        ledger.begin(now());
        advance(ms(120)).await;
        ledger.finish(now());
        advance(ms(10)).await;
    }
    assert_eq!(ledger.elapsed(&clock, now()), ms(20));
}

// Catches: a clock started during a stop loses active time after resume.
#[tokio::test(start_paused = true)]
async fn a_clock_started_inside_a_suspension_counts_only_the_time_after_the_stop() {
    let mut ledger = Ledger::new();
    ledger.begin(now());
    advance(ms(60)).await;

    let clock = ledger.start_clock(now());
    advance(ms(300)).await;
    assert_eq!(ledger.elapsed(&clock, now()), Duration::ZERO);
    ledger.finish(now());
    advance(ms(80)).await;
    assert_eq!(ledger.elapsed(&clock, now()), ms(80));
}

// Catches: one offset is reused for clocks started on either side of a stop.
#[tokio::test(start_paused = true)]
async fn clocks_either_side_of_a_suspension_each_see_only_their_own_share() {
    let mut ledger = Ledger::new();
    let before = ledger.start_clock(now());
    advance(ms(30)).await;
    ledger.begin(now());
    advance(ms(400)).await;
    ledger.finish(now());

    let after = ledger.start_clock(now());
    advance(ms(70)).await;
    assert_eq!(ledger.elapsed(&before, now()), ms(100));
    assert_eq!(ledger.elapsed(&after, now()), ms(70));
}

// Catches: elapsed goes backwards or advances when the stop moves from the
// in-progress timestamp to the finished total.
#[tokio::test(start_paused = true)]
async fn elapsed_never_decreases_across_the_end_of_a_suspension() {
    let mut ledger = Ledger::new();
    let clock = ledger.start_clock(now());
    advance(ms(20)).await;
    ledger.begin(now());
    assert_eq!(ledger.elapsed(&clock, now()), ms(20));
    advance(ms(60)).await;
    assert_eq!(ledger.elapsed(&clock, now()), ms(20));
    ledger.finish(now());
    assert_eq!(ledger.elapsed(&clock, now()), ms(20));
}

// Catches: timeout accounting charges a stop still open when SIGCONT arrives.
#[tokio::test(start_paused = true)]
async fn a_suspension_is_not_charged_to_a_clock_that_started_before_it() {
    let mut ledger = Ledger::new();
    let clock = ledger.start_clock(now());
    ledger.begin(now());
    advance(ms(120)).await;
    assert_eq!(ledger.elapsed(&clock, now()), Duration::ZERO);
    ledger.finish(now());
    assert_eq!(ledger.elapsed(&clock, now()), Duration::ZERO);
}

// Catches: active time is discounted even with no stop.
#[tokio::test(start_paused = true)]
async fn time_outside_a_suspension_still_counts() {
    let ledger = Ledger::new();
    let clock = ledger.start_clock(now());
    advance(ms(80)).await;
    assert_eq!(ledger.elapsed(&clock, now()), ms(80));
}

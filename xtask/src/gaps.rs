//! `cargo xtask gaps`: what stands between the scores and the goal, in the
//! order the planner should take it.

use crate::json::quoted;
use crate::{
    Problem, Verdict, accepts, bench, journey, ledger, lock, roadmap, score, testrun, workspace,
};
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Enables per-phase timing lines on stderr when set to a non-empty value
/// other than `0`.
const TIMING_VAR: &str = "XTASK_GAPS_TIMING";
/// How many slowest test programs to include in the timing breakdown, matching
/// ledger records.
const SLOWEST_PROGRAMS: usize = 10;

/// Whether `value` turns phase timing on.
fn timing_enabled(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| !value.is_empty() && value != "0")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitKind {
    Place,
    ActivityLock,
}

/// Tracks cumulative lock wait durations heard from `lock::watch`.
#[derive(Default)]
struct WaitState {
    active: Option<(WaitKind, Instant)>,
    place: Duration,
    activity_lock: Duration,
}

impl WaitState {
    fn credit(&mut self, kind: WaitKind, elapsed: Duration) {
        match kind {
            WaitKind::Place => self.place += elapsed,
            WaitKind::ActivityLock => self.activity_lock += elapsed,
        }
    }

    fn on_event(&mut self, wait: Option<lock::Wait>, now: Instant) {
        if let Some((kind, started)) = self.active.take() {
            self.credit(kind, now.saturating_duration_since(started));
        }
        if let Some(wait) = wait {
            let kind = match wait {
                // Waiting on the target directory is part of waiting for a place.
                lock::Wait::Target | lock::Wait::Place => WaitKind::Place,
                lock::Wait::Activity => WaitKind::ActivityLock,
            };
            self.active = Some((kind, now));
        }
    }

    fn totals(&mut self, now: Instant) -> (Duration, Duration) {
        if let Some((kind, started)) = self.active {
            self.credit(kind, now.saturating_duration_since(started));
            self.active = Some((kind, now));
        }
        (self.place, self.activity_lock)
    }
}

fn wait_delta(before: (Duration, Duration), after: (Duration, Duration)) -> Duration {
    after.0.saturating_sub(before.0) + after.1.saturating_sub(before.1)
}

fn snapshot_waits(waits: &Option<Arc<Mutex<WaitState>>>) -> (Duration, Duration) {
    match waits {
        Some(waits) => waits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .totals(Instant::now()),
        None => (Duration::ZERO, Duration::ZERO),
    }
}

/// Formats `seconds` via `ledger::Seconds::show`, replacing its proof header
/// and prefixing every line with `gaps timing: ` so callers can filter it from
/// stderr.
fn format_timings(seconds: &ledger::Seconds) -> String {
    let shown = seconds.show();
    let mut lines = shown.lines();
    let _header = lines.next();
    let mut out = String::from("gaps timing: where gaps' time went, in seconds:\n");
    for line in lines {
        out.push_str("gaps timing: ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// A gap isn't a failure of this command. A broken spec quote is, as in
/// `score`, because the list can't be trusted while one exists. So is a
/// promise that only a `t2` check proves.
pub fn run(json: bool) -> Result<Verdict, Problem> {
    let total_start = Instant::now();
    let timing = timing_enabled(env::var_os(TIMING_VAR).as_deref());
    let waits = if timing {
        let state = Arc::new(Mutex::new(WaitState::default()));
        let watcher = Arc::clone(&state);
        lock::watch(Box::new(move |wait| {
            watcher
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .on_event(wait, Instant::now());
        }));
        Some(state)
    } else {
        None
    };

    let root = workspace::root()?;
    // `gaps` runs no step that spends, nor one that needs such a step, so the
    // nightly job's last run says whether one passes. Only then does `gaps`
    // need GitHub, and it asks first, so a run that can't reach it stops early.
    // `github_lookup` covers checking `journey::left_out` and, when paid steps
    // exist, reading `Roadmap details` from GitHub.
    let github_start = Instant::now();
    let details = match journey::left_out(&root)? {
        0 => String::new(),
        _ => roadmap::last_details(&root)?,
    };
    let github_lookup = github_start.elapsed();

    let mut hold = lock::testing(&root)?;

    let before_tests = snapshot_waits(&waits);
    let before_phases = timing.then(testrun::phases);
    let measured = score::measure(&root, &mut hold)?;
    let test_phases = before_phases
        .map(|before| testrun::phases().saturating_sub(before))
        .unwrap_or_default();
    let after_tests = snapshot_waits(&waits);
    let tests = measured
        .tests
        .saturating_sub(wait_delta(before_tests, after_tests));
    let programs = if timing {
        testrun::slowest(SLOWEST_PROGRAMS)
    } else {
        Vec::new()
    };

    let report_start = Instant::now();
    let score = measured.score;
    score::report_findings(&score);
    let verdict = if score.findings.is_empty() {
        Verdict::Pass
    } else {
        Verdict::Fail
    };
    let scoring = measured.scoring + report_start.elapsed();

    let before_journey = snapshot_waits(&waits);
    let journey_start = Instant::now();
    let outcomes = journey::outcomes(&root, &journey::Keys::new())?;
    let journey_wall = journey_start.elapsed();
    drop(hold);
    let after_journey = snapshot_waits(&waits);
    let (place_wait, activity_lock_wait) = after_journey;
    let journey = journey_wall.saturating_sub(wait_delta(before_journey, after_journey));
    let walked_steps = if timing {
        journey::walked().map_or_else(Vec::new, |(steps, _)| steps)
    } else {
        Vec::new()
    };

    let ledger_start = Instant::now();
    let values = ledger::at_head(&root)?.map_or_else(BTreeMap::new, |record| record.budgets);
    let budgets = bench::read_budgets(&root)?;
    let ledger = ledger_start.elapsed();

    let passed =
        |o: &journey::Outcome| o.state == "pass" || (o.spends && roadmap::passed_in(&details, o));
    let steps: Vec<_> = outcomes.iter().filter(|o| !passed(o)).collect();
    // The planner works on one milestone at a time: the first in roadmap
    // order that has a step still to pass.
    let milestone = journey::milestones(&root)?
        .into_iter()
        .map(|milestone| milestone.name)
        .find(|name| steps.iter().any(|step| step.milestone == *name));
    let missed = accepts::missed(&budgets, &values);
    if json {
        let steps: Vec<String> = steps
            .iter()
            .map(|step| {
                format!(
                    "{{\"id\":{},\"name\":{},\"milestone\":{},\"state\":{}}}",
                    step.id,
                    quoted(&step.name),
                    quoted(&step.milestone),
                    quoted(step.state)
                )
            })
            .collect();
        let missed: Vec<String> = missed
            .iter()
            .map(|budget| {
                format!(
                    "{{\"key\":{},\"name\":{},\"target\":{},\"value\":{}}}",
                    quoted(budget.key),
                    quoted(budget.name),
                    budget.target,
                    budget
                        .value
                        .map_or("null".to_string(), |value| value.to_string())
                )
            })
            .collect();
        let promises: Vec<String> = score
            .unproven
            .iter()
            .map(|(heading, sentence)| {
                format!(
                    "{{\"heading\":{},\"sentence\":{}}}",
                    quoted(heading),
                    quoted(sentence)
                )
            })
            .collect();
        println!(
            "{{\"milestone\":{},\"steps\":[{}],\"budgets\":[{}],\"promises\":[{}]}}",
            milestone.map_or("null".to_string(), |name| quoted(&name)),
            steps.join(","),
            missed.join(","),
            promises.join(",")
        );
    } else {
        if let Some(name) = milestone {
            println!("milestone {name}");
        }
        for step in steps {
            println!(
                "step {} {} {}: {}",
                step.id, step.state, step.milestone, step.name
            );
        }
        for budget in missed {
            let value = budget
                .value
                .map_or("none".to_string(), |value| value.to_string());
            println!(
                "budget {} {value} of {} {}",
                budget.key, budget.target, budget.name
            );
        }
        for (heading, sentence) in &score.unproven {
            println!("promise {heading}: {sentence}");
        }
    }

    if timing {
        let journey_s = journey.as_secs_f64();
        let steps_sum: f64 = walked_steps.iter().map(|(_, s)| *s).sum();
        let journey_setup = (journey_s - steps_sum).max(0.0);
        let seconds = ledger::Seconds {
            spent: vec![
                ("github_lookup".to_string(), github_lookup.as_secs_f64()),
                ("place".to_string(), place_wait.as_secs_f64()),
                (
                    "activity_lock".to_string(),
                    activity_lock_wait.as_secs_f64(),
                ),
                (
                    "test_compile".to_string(),
                    test_phases.compile.as_secs_f64(),
                ),
                ("test_run".to_string(), test_phases.run.as_secs_f64()),
                ("tests".to_string(), tests.as_secs_f64()),
                ("scoring".to_string(), scoring.as_secs_f64()),
                ("journey_setup".to_string(), journey_setup),
                ("journey".to_string(), journey_s),
                ("ledger".to_string(), ledger.as_secs_f64()),
                ("total".to_string(), total_start.elapsed().as_secs_f64()),
            ],
            steps: walked_steps,
            programs,
        };
        eprint!("{}", format_timings(&seconds));
    }

    Ok(verdict)
}

#[cfg(test)]
mod tests {
    use super::{WaitState, format_timings, timing_enabled};
    use crate::ledger::{Program, Seconds};
    use crate::lock::Wait;
    use std::ffi::OsStr;
    use std::time::{Duration, Instant};

    #[test]
    fn timing_env_var_recognizes_enabled_and_disabled_values() {
        for off in [None, Some(""), Some("0")] {
            assert!(!timing_enabled(off.map(OsStr::new)), "{off:?}");
        }
        for on in ["1", "true", "yes"] {
            assert!(timing_enabled(Some(OsStr::new(on))), "{on:?}");
        }
    }

    #[test]
    fn wait_state_tracks_place_target_and_activity_lock_waits() {
        let start = Instant::now();
        let mut state = WaitState::default();
        assert_eq!(state.totals(start), (Duration::ZERO, Duration::ZERO));

        state.on_event(Some(Wait::Target), start + Duration::from_millis(10));
        state.on_event(Some(Wait::Place), start + Duration::from_millis(35));
        state.on_event(None, start + Duration::from_millis(85));
        state.on_event(Some(Wait::Activity), start + Duration::from_millis(100));
        assert_eq!(
            state.totals(start + Duration::from_millis(160)),
            (Duration::from_millis(75), Duration::from_millis(60))
        );
        state.on_event(None, start + Duration::from_millis(200));
        assert_eq!(
            state.totals(start + Duration::from_millis(250)),
            (Duration::from_millis(75), Duration::from_millis(100))
        );
    }

    #[test]
    fn format_timings_prefixes_every_line_from_ledger_seconds() {
        let seconds = Seconds {
            spent: vec![
                ("github_lookup".to_string(), 0.12),
                ("place".to_string(), 0.25),
                ("activity_lock".to_string(), 0.05),
                ("test_compile".to_string(), 2.1),
                ("test_run".to_string(), 3.1),
                ("tests".to_string(), 5.2),
                ("scoring".to_string(), 0.04),
                ("journey_setup".to_string(), 0.3),
                ("journey".to_string(), 1.4),
                ("ledger".to_string(), 0.02),
                ("total".to_string(), 7.0),
            ],
            steps: vec![(1, 0.6), (2, 0.5)],
            programs: vec![Program {
                package: "demo".to_string(),
                name: "unittests src/lib.rs".to_string(),
                seconds: 1.2,
                tests: None,
            }],
        };
        assert_eq!(
            format_timings(&seconds),
            "gaps timing: where gaps' time went, in seconds:\n\
             gaps timing:   github lookup 0.1\n\
             gaps timing:   place 0.2\n\
             gaps timing:   activity lock 0.1\n\
             gaps timing:   test compile 2.1\n\
             gaps timing:   test run 3.1\n\
             gaps timing:   tests 5.2\n\
             gaps timing:   scoring 0.0\n\
             gaps timing:   journey setup 0.3\n\
             gaps timing:   journey 1.4\n\
             gaps timing:   ledger 0.0\n\
             gaps timing:   total 7.0\n\
             gaps timing:   step 1 0.6\n\
             gaps timing:   step 2 0.5\n\
             gaps timing:   demo unittests src/lib.rs 1.2\n"
        );
    }
}

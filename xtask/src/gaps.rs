//! `cargo xtask gaps`: what stands between the scores and the goal, in the
//! order the planner should take it.

use crate::json::quoted;
use crate::merge::{self, Clock};
use crate::{
    Problem, Verdict, accepts, bench, journey, ledger, lock, roadmap, score, testrun, workspace,
};
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Enables per-phase timing lines on stderr when set to a non-empty value
/// other than `0`.
const TIMING_VAR: &str = "XTASK_GAPS_TIMING";
/// Phase and lock-wait keys reported by `XTASK_GAPS_TIMING`, in the order
/// documented in HARNESS.md.
const PHASES: [&str; 11] = [
    "github_lookup",
    merge::LOCK_WAITS[0],
    merge::LOCK_WAITS[1],
    "test_compile",
    "test_run",
    "tests",
    "scoring",
    "journey_setup",
    "journey",
    "ledger",
    "total",
];

/// Whether `value` turns phase timing on.
fn timing_enabled(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| !value.is_empty() && value != "0")
}

/// Cumulative seconds spent waiting on locks so far at `at`.
fn lock_wait_total(clock: &mut Clock, at: Instant) -> f64 {
    merge::LOCK_WAITS
        .iter()
        .map(|name| clock.seconds_at(name, at))
        .sum()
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
    let clock = timing.then(|| {
        let clock = Arc::new(Mutex::new(Clock::new(&PHASES)));
        let watcher = Arc::downgrade(&clock);
        lock::watch(Box::new(move |wait| {
            if let Some(clock) = watcher.upgrade() {
                merge::locked(&clock).on_wait(wait);
            }
        }));
        clock
    });
    let lock_clock = || clock.as_ref().map(|clock| merge::locked(clock));

    let root = workspace::root()?;
    // `gaps` runs no step that spends, nor one that needs such a step, so the
    // nightly job's last run says whether one passes. Only then does `gaps`
    // need GitHub, and it asks first, so a run that can't reach it stops early.
    // `github_lookup` covers checking `journey::left_out` and, when paid steps
    // exist, reading `Roadmap details` from GitHub.
    if let Some(mut clock) = lock_clock() {
        clock.phase(Some("github_lookup"));
    }
    let details = match journey::left_out(&root)? {
        0 => String::new(),
        _ => roadmap::last_details(&root)?,
    };
    if let Some(mut clock) = lock_clock() {
        clock.phase(None);
    }

    let mut hold = lock::testing(&root)?;

    let before_tests =
        lock_clock().map_or(0.0, |mut clock| lock_wait_total(&mut clock, Instant::now()));
    let before_phases = timing.then(testrun::phases);
    let measured = score::measure(&root, &mut hold)?;
    let test_phases = before_phases
        .map(|before| testrun::phases().saturating_sub(before))
        .unwrap_or_default();
    if let Some(mut clock) = lock_clock() {
        let waited = (lock_wait_total(&mut clock, Instant::now()) - before_tests).max(0.0);
        let tests = (measured.tests.as_secs_f64() - waited).max(0.0);
        clock.add("test_compile", test_phases.compile.as_secs_f64());
        clock.add("test_run", test_phases.run.as_secs_f64());
        clock.add("tests", tests);
        clock.add("scoring", measured.scoring.as_secs_f64());
    }
    let programs = if timing {
        testrun::slowest(merge::SLOWEST)
    } else {
        Vec::new()
    };

    if let Some(mut clock) = lock_clock() {
        clock.phase(Some("scoring"));
    }
    let score = measured.score;
    score::report_findings(&score);
    let verdict = if score.findings.is_empty() {
        Verdict::Pass
    } else {
        Verdict::Fail
    };
    if let Some(mut clock) = lock_clock() {
        clock.phase(None);
    }

    if let Some(mut clock) = lock_clock() {
        clock.phase(Some("journey"));
    }
    let outcomes = journey::outcomes(&root, &journey::Given::default())?;
    drop(hold);
    let walked_steps = if let Some(mut clock) = lock_clock() {
        clock.phase(None);
        let steps = journey::walked().map_or_else(Vec::new, |(steps, _)| steps);
        let steps_sum: f64 = steps.iter().map(|(_, s)| *s).sum();
        let journey_setup = (clock.seconds("journey") - steps_sum).max(0.0);
        clock.add("journey_setup", journey_setup);
        steps
    } else {
        Vec::new()
    };

    if let Some(mut clock) = lock_clock() {
        clock.phase(Some("ledger"));
    }
    let values = ledger::at_head(&root)?.map_or_else(BTreeMap::new, |record| record.budgets);
    let budgets = bench::read_budgets(&root)?;
    if let Some(mut clock) = lock_clock() {
        clock.phase(None);
    }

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
                    "{{\"id\":{},\"name\":{},\"milestone\":{},\"state\":{},\"spend\":{}}}",
                    step.id,
                    quoted(&step.name),
                    quoted(&step.milestone),
                    quoted(step.state),
                    step.spends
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

    if let Some(mut clock) = lock_clock() {
        clock.add("total", total_start.elapsed().as_secs_f64());
        let seconds = ledger::Seconds {
            spent: clock.finish(),
            steps: walked_steps,
            programs,
        };
        eprint!("{}", format_timings(&seconds));
    }

    Ok(verdict)
}

#[cfg(test)]
mod tests {
    use super::{format_timings, lock_wait_total, timing_enabled};
    use crate::ledger::{Program, Seconds};
    use crate::lock::Wait;
    use crate::merge::{Clock, LOCK_WAITS};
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
    fn lock_wait_total_sums_place_target_and_activity_lock_waits() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let mut clock = Clock::new(&LOCK_WAITS);
        assert_eq!(lock_wait_total(&mut clock, start), 0.0);

        clock.on_wait_at(Some(Wait::Target), ms(125));
        clock.on_wait_at(Some(Wait::Place), ms(250));
        clock.on_wait_at(None, ms(500));
        clock.on_wait_at(Some(Wait::Activity), ms(625));
        assert_eq!(lock_wait_total(&mut clock, ms(875)), 0.625);
        clock.on_wait_at(None, ms(1000));
        assert_eq!(lock_wait_total(&mut clock, ms(1125)), 0.75);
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
